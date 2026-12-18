//! Runs one latency schedule through a baseline and a candidate driver, and
//! compares what they recorded.
//!
//! A run folder holds each block's job, timeline and driver stderr,
//! `report.json`, and `run.json`, which pins the corpus, every alignment, the
//! settings, both drivers and the schedule. A field block also keeps what the
//! field saw of each trial, and a daemon block the sandbox home its hosted
//! daemon ran in. A run builds every block's job before it creates the
//! folder, and scores itself once its blocks end. Unless it retains trial
//! text, it records in `run.json` that it can't be compared again, then
//! deletes the timelines and field files, the only files holding what was
//! typed, and the sandboxes with them. It deletes them on every exit, failed
//! or cancelled too. Comparing a retained run reads only the folder and the
//! corpus, so it can be repeated with other margins.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aria_bench_driver::{
    Admission, Depth, Device, Engine, JobError, LONGEST_ENTRY, LatencyJob, LatencyTrial, Origin,
    Output, OwnVoice, Pacing, Runner, RunnerKind, TimelineError, part_path,
    read_partial_timeline_for, read_timeline_for, write_latency_job,
};
use aria_kit::audio::{canonical_duration, canonical_samples};
use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::private_fs::{self, PrivateDirectoryError};
use serde::{Deserialize, Serialize};

use super::block::{self, BlockEnd, Opening};
use super::compare::{
    Condition, Evidence, Identity, Margins, Policy, Report, Row, Sides, TextSource, judge,
    unwritten,
};
use super::pasteboard::Pasteboard;
use super::record::{
    BlockRecord, CorpusRecord, DriverRecord, Ended, FieldRecord, RUN_FILE, RunFile, SCORING,
    TextRecord, TrialRecord, VERSION, Versioned, block_ids,
};
use super::report::{REPORT_FILE, WarmUpFile, warm_up_outcome, write_report};
use super::schedule::{Block, ScheduleError, Side, schedule};
use super::score::Reference;
use super::target::{Field, Sealed, TargetError};
use super::{Alignment, AlignmentError, Comparison};
use crate::speech::corpus::{Corpus, CorpusEntry, CorpusError};
use crate::speech::driver::{Driver, DriverError};

/// Each block opens with this trial, replaying the first entry without
/// padding, so no scheduled trial pays for a cold process.
pub(super) const WARM_UP: u64 = 0;

/// Everything both builds run alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub backend: String,
    pub model: Option<PathBuf>,
    pub device: Option<Device>,
    pub language: Option<String>,
    pub depth: Depth,
    /// Runs before runners were recorded ran the pipeline.
    #[serde(default)]
    pub runner: RunnerKind,
    /// A daemon run with these passes only the owner's voice. Runs before
    /// this was recorded passed every voice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_voice: Option<OwnVoice>,
    pub output: Output,
    pub origin: Origin,
    pub repeats: u32,
    pub seed: u64,
    pub stride_samples: u64,
    pub chunk_samples: u32,
    pub release_delay_ms: u32,
    /// A trial whose scheduler sent a chunk later than this is invalid.
    pub max_late_ms: u64,
    /// How long a field has to show what the driver posted.
    pub receipt_ms: u64,
}

impl Settings {
    pub(super) fn condition(&self) -> Result<Condition, LatencyRunError> {
        self.depth
            .delivery()
            .map(Condition::from)
            .ok_or(LatencyRunError::Depth(self.depth.name()))
    }

    /// Which words each press must let out.
    pub(super) const fn admission(&self) -> Admission {
        match self.own_voice {
            Some(_) => Admission::OwnerOnly,
            None => Admission::Everyone,
        }
    }

    fn engine(&self) -> Engine {
        Engine {
            backend: self.backend.clone(),
            model: self.model.clone(),
            device: self.device,
            language: self.language.clone(),
            python: None,
        }
    }

    const fn pacing(&self) -> Pacing {
        Pacing {
            origin: self.origin,
            release_delay_ms: self.release_delay_ms,
            chunk_samples: self.chunk_samples,
        }
    }
}

/// One run: a corpus, the settings, the two builds, the margins its
/// report judges by, and what becomes of the text each trial typed.
pub struct Plan<'p> {
    pub corpus: &'p Corpus,
    pub settings: Settings,
    pub baseline: &'p Driver,
    pub candidate: &'p Driver,
    pub margins: Margins,
    pub text: TrialText,
}

/// What a run does with the text its trials typed once its report is
/// written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrialText {
    /// Keep it, so `compare_run` can score the run again.
    Retain,
    /// Delete it, so only the report and the run's record remain.
    Delete,
}

/// Progress names blocks and trial numbers only, never text.
#[derive(Debug)]
pub enum Progress<'a> {
    Started {
        block: usize,
        blocks: usize,
        side: Side,
        label: &'a str,
    },
    /// The block's driver finished `trial`. The warm-up is trial 0, and
    /// `trials` counts the scheduled trials after it.
    Trial {
        block: usize,
        trial: u64,
        trials: usize,
    },
    Ended {
        block: usize,
        end: &'a BlockEnd,
        stderr: &'a Path,
    },
    /// An earlier field block stopped, so this one never ran.
    Unrun { block: usize },
}

/// The field a field run types into, shared by its blocks.
enum SharedField<F> {
    Unopened,
    Open(F),
    /// A block stopped and may have left edits in flight, so no later block
    /// types into it.
    Stopped,
}

/// One block of the schedule, with the job its driver runs.
struct BlockJob {
    side: Side,
    name: String,
    /// The scheduled trials, after the warm-up.
    trials: Vec<TrialRecord>,
    /// How long each trial's replay lasts, by trial ID, warm-up first.
    replays: Vec<(u64, Duration)>,
    job: LatencyJob,
}

impl BlockJob {
    fn new(
        index: usize,
        block: &Block,
        entries: &[CorpusEntry],
        settings: &Settings,
        out: &Path,
    ) -> Result<Self, LatencyRunError> {
        let name = format!("block-{index:02}-{}", block.side.name());
        let trials: Vec<TrialRecord> = block
            .trials
            .iter()
            .zip(WARM_UP + 1..)
            .map(|(trial, id)| TrialRecord {
                trial: id,
                entry: trial.entry,
                id: entries[trial.entry].id.clone(),
                repeat: trial.repeat,
                padding: trial.padding,
            })
            .collect();
        let replayed: Vec<(LatencyTrial, usize)> = std::iter::once((WARM_UP, 0, 0))
            .chain(
                trials
                    .iter()
                    .map(|trial| (trial.trial, trial.entry, trial.padding)),
            )
            .map(|(trial, entry, padding_samples)| {
                let audio = entries[entry].path.clone();
                let trial = LatencyTrial {
                    trial,
                    audio,
                    padding_samples,
                };
                (trial, entry)
            })
            .collect();
        let release = Duration::from_millis(u64::from(settings.release_delay_ms));
        let replays = replayed
            .iter()
            .map(|(trial, entry)| {
                let replay =
                    entries[*entry].duration + canonical_duration(trial.padding_samples) + release;
                (trial.trial, replay)
            })
            .collect();
        let job = LatencyJob::new(
            settings.depth.clone(),
            settings.engine(),
            match settings.runner {
                RunnerKind::Pipeline => Runner::Pipeline,
                RunnerKind::Daemon => Runner::Daemon {
                    home: out.join(sandbox(&name)),
                    own_voice: settings.own_voice.clone(),
                },
            },
            settings.output,
            settings.pacing(),
            replayed.into_iter().map(|(trial, _)| trial).collect(),
            out.join(typed_timeline(&name)),
        )
        .map_err(LatencyRunError::InvalidJob)?;
        Ok(Self {
            side: block.side,
            name,
            trials,
            replays,
            job,
        })
    }
}

/// Runs every block of the schedule into `out`, which must not exist yet,
/// then scores the run and writes its report. A field run types into the
/// field `launch` opens, until a field block stops; every field block after
/// it is left unrun. Unless the plan retains trial text, the text is deleted
/// even when scoring or a block fails, or the run is cancelled.
pub fn run<F: Field>(
    plan: &Plan<'_>,
    out: &Path,
    launch: &mut impl FnMut(&CancelToken) -> Result<F, TargetError>,
    progress: &mut (impl FnMut(Progress<'_>) + Send),
    cancel: &CancelToken,
) -> Result<Compared, LatencyRunError> {
    let settings = &plan.settings;
    settings.condition()?;
    if settings.own_voice.is_some() && settings.runner != RunnerKind::Daemon {
        return Err(LatencyRunError::OwnVoiceNeedsDaemon);
    }
    if settings.runner == RunnerKind::Daemon && !matches!(settings.depth, Depth::Pipeline { .. }) {
        return Err(LatencyRunError::DaemonNeedsPipeline(settings.depth.name()));
    }
    let unwritten: Vec<String> = unwritten(&settings.depth, plan.corpus)
        .map(str::to_owned)
        .collect();
    if !unwritten.is_empty() {
        return Err(LatencyRunError::MissingWritten(unwritten));
    }
    let entries = plan.corpus.entries();
    let alignments = alignments(plan.corpus)?;
    let blocks = schedule(
        entries.len(),
        settings.repeats,
        settings.stride_samples,
        settings.seed,
    )?;
    let pacing = settings.pacing();
    let longest_padding = settings.stride_samples - 1;
    let unfit: Vec<String> = entries
        .iter()
        .filter(|entry| !pacing.fits(longest_padding, canonical_samples(entry.duration)))
        .map(|entry| entry.id.clone())
        .collect();
    if !unfit.is_empty() {
        return Err(LatencyRunError::Unfit(unfit));
    }
    if Duration::from_millis(settings.receipt_ms) > LONGEST_ENTRY {
        return Err(LatencyRunError::Receipt(settings.receipt_ms));
    }
    let jobs = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| BlockJob::new(index, block, entries, settings, out))
        .collect::<Result<Vec<_>, _>>()?;
    create_folder(out)?;
    let count = jobs.len();
    let mut typed = TypedFiles {
        out,
        blocks: Vec::with_capacity(count),
        text: plan.text,
    };
    let receipt = Duration::from_millis(settings.receipt_ms);
    let mut field: SharedField<F> = SharedField::Unopened;
    let mut records = Vec::with_capacity(count);
    for (index, block) in jobs.into_iter().enumerate() {
        let BlockJob {
            side,
            name,
            trials,
            replays,
            job,
        } = block;
        let driver = match side {
            Side::Baseline => plan.baseline,
            Side::Candidate => plan.candidate,
        };
        typed.blocks.push(name.clone());
        let timeline = typed_timeline(&name);
        let opened = match std::mem::replace(&mut field, SharedField::Unopened) {
            SharedField::Stopped => {
                field = SharedField::Stopped;
                progress(Progress::Unrun { block: index });
                records.push(BlockRecord {
                    side: side.into(),
                    timeline,
                    field: None,
                    trials,
                    ended: Ended::Unrun,
                });
                continue;
            }
            SharedField::Unopened => None,
            SharedField::Open(target) => Some(target),
        };
        progress(Progress::Started {
            block: index,
            blocks: count,
            side,
            label: driver.label(),
        });
        let job_file = out.join(format!("{name}.json"));
        write_latency_job(&job_file, &job)?;
        let housed;
        let driver = match job.runner() {
            Runner::Pipeline => driver,
            Runner::Daemon { home, .. } => {
                create_folder(home)?;
                housed = driver.in_home(home);
                &housed
            }
        };
        let scheduled = trials.len();
        let mut trial_done = |trial| {
            progress(Progress::Trial {
                block: index,
                trial,
                trials: scheduled,
            });
        };
        let (end, stderr_tail, field_file) = match settings.output {
            Output::Memory => {
                let timed = block::time(driver, &job_file, &replays, trial_done, cancel)?;
                (timed.end, timed.stderr_tail, None)
            }
            Output::Field => {
                let mut open = || launch(cancel);
                let mut target = Opening::new(opened, &mut open);
                let fielded = block::time_field(
                    driver,
                    &job_file,
                    &replays,
                    &mut target,
                    receipt,
                    &mut trial_done,
                    cancel,
                )?;
                let target = target.into_field().map_err(LatencyRunError::Field)?;
                field = match target {
                    Some(target) if fielded.end == BlockEnd::Complete => SharedField::Open(target),
                    None if fielded.end == BlockEnd::Complete => SharedField::Unopened,
                    _ => SharedField::Stopped,
                };
                let file = typed_field(&name);
                write_field(&out.join(&file), fielded.sealed)?;
                (fielded.end, fielded.stderr_tail, Some(file))
            }
            Output::Clipboard => {
                let mut open = Pasteboard::open;
                let mut pasteboard = Opening::new(None, &mut open);
                let checked = block::time_field(
                    driver,
                    &job_file,
                    &replays,
                    &mut pasteboard,
                    receipt,
                    &mut trial_done,
                    cancel,
                )?;
                pasteboard.into_field().map_err(LatencyRunError::Field)?;
                // The seal only checked the copy: the driver timed it, and the
                // timeline holds what it copied.
                (checked.end, checked.stderr_tail, None)
            }
        };
        let stderr = out.join(format!("{name}.stderr"));
        write_new(&stderr, stderr_tail.as_bytes())?;
        if end == BlockEnd::Complete {
            read_timeline_for(&out.join(&timeline), block_ids(&trials))?;
        }
        progress(Progress::Ended {
            block: index,
            end: &end,
            stderr: &stderr,
        });
        records.push(BlockRecord {
            side: side.into(),
            timeline,
            field: field_file,
            trials,
            ended: Ended::from(&end),
        });
    }
    if let SharedField::Open(target) = field
        && let Err(error) = target.finish()
    {
        tracing::warn!(
            error = aria_kit::primitives::error_chain(&error),
            "the field target did not stop cleanly"
        );
    }
    let mut record = RunFile {
        version: VERSION,
        scoring: SCORING,
        corpus: CorpusRecord {
            name: plan.corpus.name().to_owned(),
            folder: plan.corpus.folder().to_owned(),
            sha256: plan.corpus.sha256().to_owned(),
        },
        alignments: entries
            .iter()
            .zip(&alignments)
            .map(|(entry, alignment)| (entry.id.clone(), alignment.sha256().to_owned()))
            .collect(),
        settings: settings.clone(),
        baseline: DriverRecord::from(plan.baseline),
        candidate: DriverRecord::from(plan.candidate),
        blocks: records,
        text: TextRecord::Retained,
    };
    let compared = score(out, &record, plan.corpus, &alignments, plan.margins);
    record.text = match (plan.text, &compared) {
        (TrialText::Retain, _) => TextRecord::Retained,
        (TrialText::Delete, Ok(_)) => TextRecord::DeletedAfterReport,
        (TrialText::Delete, Err(_)) => TextRecord::DeletedUnscored,
    };
    let path = out.join(RUN_FILE);
    let bytes = serde_json::to_vec_pretty(&record).map_err(|source| LatencyRunError::Record {
        path: path.clone(),
        source,
    })?;
    write_new(&path, &bytes)?;
    if plan.text == TrialText::Delete {
        typed.delete()?;
    }
    compared
}

/// The files in a run folder that hold what its trials typed: each block's
/// timeline, finished or left as the part file of a stopped driver, what the
/// field saw, and a daemon block's sandbox. Unless the run retains them, they
/// go on every exit from it.
struct TypedFiles<'o> {
    out: &'o Path,
    /// The name of each block that started.
    blocks: Vec<String>,
    text: TrialText,
}

impl TypedFiles<'_> {
    /// Removes every typed file it can, and fails with the first it can't.
    fn delete(&mut self) -> Result<(), LatencyRunError> {
        let mut failed = None;
        for name in &self.blocks {
            let timeline = self.out.join(typed_timeline(name));
            let part = part_path(&timeline);
            for path in [timeline, part, self.out.join(typed_field(name))] {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => {
                        failed.get_or_insert(LatencyRunError::Io { path, source });
                    }
                }
            }
            let home = self.out.join(sandbox(name));
            match fs::remove_dir_all(&home) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    failed.get_or_insert(LatencyRunError::Io { path: home, source });
                }
            }
        }
        match failed {
            None => {
                self.blocks.clear();
                Ok(())
            }
            Some(error) => Err(error),
        }
    }
}

impl Drop for TypedFiles<'_> {
    fn drop(&mut self) {
        if self.text == TrialText::Delete
            && let Err(error) = self.delete()
        {
            tracing::warn!(
                error = aria_kit::primitives::error_chain(&error),
                "trial text was left in the run folder"
            );
        }
    }
}

fn typed_timeline(block: &str) -> String {
    format!("{block}.jsonl")
}

fn typed_field(block: &str) -> String {
    format!("{block}.field.jsonl")
}

fn sandbox(block: &str) -> String {
    format!("{block}.home")
}

/// The comparison of a run folder's two builds under `margins`.
#[derive(Debug)]
pub struct Compared {
    pub report: Report,
    pub condition: Condition,
    pub output: Output,
    pub baseline: String,
    pub candidate: String,
    /// Why the comparison only measures, whatever its margins.
    pub measure_only: Option<String>,
    /// How the alignments match receipts, each once.
    pub comparisons: Vec<Comparison>,
}

/// Rebuilds every row from the run folder and the corpus it pins, compares
/// the builds, and writes `report.json` beside `run.json`. A run that
/// deleted its trial text is refused.
pub fn compare_run(dir: &Path, margins: Margins) -> Result<Compared, LatencyRunError> {
    let path = dir.join(RUN_FILE);
    let text = fs::read(&path).map_err(|source| LatencyRunError::Io {
        path: path.clone(),
        source,
    })?;
    let malformed = |source| LatencyRunError::Record {
        path: path.clone(),
        source,
    };
    let Versioned { version } = serde_json::from_slice(&text).map_err(malformed)?;
    if version != VERSION {
        return Err(LatencyRunError::Version(version));
    }
    let record: RunFile = serde_json::from_slice(&text).map_err(malformed)?;
    if record.scoring != SCORING {
        return Err(LatencyRunError::Scoring(record.scoring));
    }
    match record.text {
        TextRecord::Retained => {}
        TextRecord::DeletedAfterReport => {
            return Err(LatencyRunError::Unrescorable(dir.join(REPORT_FILE)));
        }
        TextRecord::DeletedUnscored => return Err(LatencyRunError::Unscored),
    }
    let corpus = Corpus::load(&record.corpus.folder)?;
    if corpus.name() != record.corpus.name || corpus.sha256() != record.corpus.sha256 {
        return Err(LatencyRunError::CorpusChanged(record.corpus.name));
    }
    validate_blocks(&record.blocks, &corpus)
        .map_err(|reason| malformed(serde::de::Error::custom(reason)))?;
    let alignments = alignments(&corpus)?;
    for (entry, alignment) in corpus.entries().iter().zip(&alignments) {
        if record.alignments.get(&entry.id).map(String::as_str) != Some(alignment.sha256()) {
            return Err(LatencyRunError::AlignmentChanged(entry.id.clone()));
        }
    }
    score(dir, &record, &corpus, &alignments, margins)
}

/// Refuses blocks that name an entry other than the corpus's at their
/// index, or a file outside the run folder.
fn validate_blocks(blocks: &[BlockRecord], corpus: &Corpus) -> Result<(), String> {
    for (index, block) in blocks.iter().enumerate() {
        if let Some(name) = std::iter::once(&block.timeline)
            .chain(&block.field)
            .find(|name| Path::new(name).file_name() != Some(OsStr::new(name)))
        {
            return Err(format!(
                "block {index} names {name}, which is no file in the run folder"
            ));
        }
        if let Some(trial) = block.trials.iter().find(|trial| {
            corpus
                .entries()
                .get(trial.entry)
                .map(|entry| entry.id.as_str())
                != Some(trial.id.as_str())
        }) {
            return Err(format!(
                "block {index} trial {} names entry {} as {}, which the corpus does not hold",
                trial.trial, trial.entry, trial.id
            ));
        }
    }
    Ok(())
}

/// Compares the builds of the run `record` describes, from the files in
/// `dir`, and writes the report there.
fn score(
    dir: &Path,
    record: &RunFile,
    corpus: &Corpus,
    alignments: &[Alignment],
    margins: Margins,
) -> Result<Compared, LatencyRunError> {
    let policy = Policy::new(&record.settings, corpus, margins)?;
    let mut rows: Sides<Vec<Row>> = Sides::default();
    let mut identities = Vec::with_capacity(record.blocks.len());
    let mut warm_ups = Vec::with_capacity(record.blocks.len());
    for block in &record.blocks {
        let timeline = dir.join(&block.timeline);
        let ids = block_ids(&block.trials);
        let read = match block.ended {
            Ended::Complete => Some(read_timeline_for(&timeline, ids)?),
            Ended::Unrun => None,
            Ended::Failed { .. }
            | Ended::Crashed { .. }
            | Ended::Refused { .. }
            | Ended::Unreceived { .. }
            | Ended::Untrusted { .. }
            | Ended::Broken { .. } => read_partial_timeline_for(&timeline, ids)?,
        };
        identities.push(read.as_ref().map(|read| Identity::from(&read.header)));
        let recorded = read.map_or_else(Vec::new, |read| read.trials);
        warm_ups.push(WarmUpFile {
            side: block.side,
            outcome: warm_up_outcome(&recorded),
        });
        let fields = block
            .field
            .as_ref()
            .map(|file| read_field(&dir.join(file)))
            .transpose()?;
        let entries = corpus.entries();
        rows.side_mut(block.side.into())
            .extend(block.trials.iter().map(|trial| {
                let evidence = Evidence {
                    trial,
                    block,
                    recorded: &recorded,
                    text: match &fields {
                        None => TextSource::Timeline,
                        Some(fields) => TextSource::Field(fields.get(&trial.trial)),
                    },
                    reference: Reference {
                        alignment: &alignments[trial.entry],
                        written: entries[trial.entry].written.as_deref(),
                        vocabulary: corpus.vocabulary(),
                    },
                };
                Row {
                    entry: trial.entry,
                    repeat: trial.repeat,
                    padding: trial.padding,
                    observed: judge(evidence, &record.settings),
                }
            }));
    }
    let compared = Compared {
        report: policy.compare(&rows, &identities),
        condition: policy.condition(),
        output: record.settings.output,
        baseline: record.baseline.label.clone(),
        candidate: record.candidate.label.clone(),
        measure_only: policy.measure_only().map(str::to_owned),
        comparisons: alignments.iter().map(Alignment::comparison).fold(
            Vec::new(),
            |mut seen, comparison| {
                if !seen.contains(&comparison) {
                    seen.push(comparison);
                }
                seen
            },
        ),
    };
    write_report(dir, &compared, warm_ups, policy.margins())?;
    Ok(compared)
}

fn alignments(corpus: &Corpus) -> Result<Vec<Alignment>, LatencyRunError> {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for entry in corpus.entries() {
        match Alignment::load(corpus, entry)? {
            Some(alignment) => found.push(alignment),
            None => missing.push(entry.id.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(LatencyRunError::MissingAlignments(missing));
    }
    Ok(found)
}

fn write_field(path: &Path, sealed: Vec<(u64, Sealed)>) -> Result<(), LatencyRunError> {
    let mut bytes = Vec::new();
    for (trial, sealed) in sealed {
        let record = FieldRecord {
            trial,
            edits: sealed.edits,
            final_text: sealed.final_text,
        };
        serde_json::to_writer(&mut bytes, &record).map_err(|source| LatencyRunError::Record {
            path: path.to_owned(),
            source,
        })?;
        bytes.push(b'\n');
    }
    write_new(path, &bytes)
}

fn read_field(path: &Path) -> Result<BTreeMap<u64, FieldRecord>, LatencyRunError> {
    let io = |source| LatencyRunError::Io {
        path: path.to_owned(),
        source,
    };
    let mut records = BTreeMap::new();
    for line in BufReader::new(fs::File::open(path).map_err(io)?).lines() {
        let record: FieldRecord =
            serde_json::from_str(&line.map_err(io)?).map_err(|source| LatencyRunError::Record {
                path: path.to_owned(),
                source,
            })?;
        records.insert(record.trial, record);
    }
    Ok(records)
}

fn create_folder(path: &Path) -> Result<(), LatencyRunError> {
    let io = |source| LatencyRunError::Io {
        path: path.to_owned(),
        source,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io)?;
    }
    fs::create_dir(path).map_err(io)?;
    private_fs::prepare_directory(path).map_err(|source| LatencyRunError::Folder {
        path: path.to_owned(),
        source,
    })
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), LatencyRunError> {
    private_fs::write_new(path, bytes).map_err(|source| LatencyRunError::Io {
        path: path.to_owned(),
        source,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum LatencyRunError {
    #[error("the {0} depth has no latency run; use pipeline, vocabulary or cleaned")]
    Depth(&'static str),
    #[error("entries without an alignment: {}", .0.join(", "))]
    MissingAlignments(Vec<String>),
    #[error(
        "entries too long to replay after the leading silence and release delay: {}",
        .0.join(", ")
    )]
    Unfit(Vec<String>),
    #[error("a receipt wait of {0} ms outlasts the longest entry; give the field less")]
    Receipt(u64),
    #[error("only a daemon run can pass only the owner's voice")]
    OwnVoiceNeedsDaemon,
    #[error("a daemon run hosts the daemon at the pipeline depth only, not {0}")]
    DaemonNeedsPipeline(&'static str),
    #[error(transparent)]
    Alignment(#[from] AlignmentError),
    #[error(transparent)]
    Corpus(#[from] CorpusError),
    #[error(transparent)]
    Schedule(#[from] ScheduleError),
    #[error(
        "the cleaned depth judges written text, but these entries have no written reference: {}",
        .0.join(", ")
    )]
    MissingWritten(Vec<String>),
    #[error("these settings make a latency job no driver runs")]
    InvalidJob(#[source] JobError),
    #[error("a latency job can't be written")]
    Job(#[from] JobError),
    #[error(transparent)]
    Driver(#[from] DriverError),
    #[error("a driver's timeline is malformed")]
    Timeline(#[from] TimelineError),
    #[error("the field target failed")]
    Field(#[source] TargetError),
    #[error("the corpus {0} changed since the run")]
    CorpusChanged(String),
    #[error("the alignment of {0} changed since the run")]
    AlignmentChanged(String),
    #[error("run record version {0} is not one this build reads")]
    Version(u32),
    #[error(
        "the run was scored under rules {0}, not the rules {SCORING} this build scores by; \
         compare it with the bench that ran it"
    )]
    Scoring(u32),
    #[error(
        "the run deleted its trial text, so it can't be compared again; its report is {}",
        .0.display()
    )]
    Unrescorable(PathBuf),
    #[error(
        "the run deleted its trial text after scoring failed, so it has no report and can't be \
         compared"
    )]
    Unscored,
    #[error("{} is malformed", path.display())]
    Record {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to secure {}", path.display())]
    Folder {
        path: PathBuf,
        #[source]
        source: PrivateDirectoryError,
    },
    #[error("failed to use {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;
    use std::rc::Rc;
    use std::time::Instant;

    use aria_bench_driver::OutputEdit;
    use serde_json::json;

    use super::*;
    use crate::latency::block::{FAKE_FIELD_PID, fake_field, fake_latency};
    use crate::latency::compare::{
        DaemonSplit, GATED_REPEATS, Invalidity, Measure, Overall, Reading, StageSplit,
    };
    use crate::latency::stats::{Rank, Verdict};
    use crate::latency::target::SealError;
    use crate::speech::corpus;

    /// When the scripted field shows each trial's text, on its own clock.
    const LANDED_NS: u64 = 2_000_000_000;

    const NO_MARGINS: Margins = Margins {
        word_p50: Some(0.0),
        word_p90: Some(0.0),
        finish_p50: Some(0.0),
        landed: Some(0.0),
        spoken_errors: Some(0.0),
    };

    struct Fixture {
        _directory: tempfile::TempDir,
        root: PathBuf,
        corpus_folder: PathBuf,
        corpus: Corpus,
    }

    /// Two half-second entries, `a` and `b`, whose words `words of ID` end
    /// at 1,000, 3,000 and 5,000 samples.
    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let corpus_folder = root.join("short");
        fs::create_dir(&corpus_folder).unwrap();
        let corpus = corpus::fixture(&corpus_folder, &["a", "b"]);
        fs::create_dir(corpus_folder.join("alignments")).unwrap();
        for entry in corpus.entries() {
            align(
                &corpus_folder,
                &entry.id,
                &entry.audio_sha256,
                "test",
                Comparison::Exact,
            );
        }
        Fixture {
            _directory: directory,
            root,
            corpus_folder,
            corpus,
        }
    }

    fn align(
        corpus_folder: &Path,
        id: &str,
        audio_sha256: &str,
        aligner: &str,
        comparison: Comparison,
    ) {
        let words: Vec<_> = ["words", "of", id]
            .iter()
            .zip([0, 2_000, 4_000])
            .map(|(spoken, start)| {
                json!({ "spoken": spoken, "speaker": "owner", "start": start, "end": start + 1_000 })
            })
            .collect();
        let groups: Vec<_> = ["words", "of", id]
            .iter()
            .map(|written| json!({ "words": 1, "written": written, "counts": true }))
            .collect();
        let alignment = json!({
            "version": 1,
            "audio_sha256": audio_sha256,
            "aligner": aligner,
            "comparison": comparison,
            "words": words,
            "groups": groups,
        });
        fs::write(
            corpus_folder.join("alignments").join(format!("{id}.json")),
            alignment.to_string(),
        )
        .unwrap();
    }

    fn settings(output: Output) -> Settings {
        Settings {
            backend: "fake".to_owned(),
            model: None,
            device: None,
            language: None,
            depth: Depth::Pipeline {
                delivery: aria_bench_driver::Delivery::Streaming,
                application: None,
            },
            runner: RunnerKind::Pipeline,
            own_voice: None,
            output,
            origin: Origin::Press,
            repeats: 2,
            seed: 7,
            stride_samples: 1_280,
            chunk_samples: 320,
            release_delay_ms: 300,
            max_late_ms: 10,
            receipt_ms: 5_000,
        }
    }

    /// Runs the schedule with fake drivers that behave as named, into `run`
    /// under the fixture.
    fn run_with(
        fixture: &Fixture,
        baseline: &str,
        candidate: &str,
    ) -> Result<PathBuf, LatencyRunError> {
        run_memory(fixture, settings(Output::Memory), baseline, candidate)
    }

    fn run_memory(
        fixture: &Fixture,
        settings: Settings,
        baseline: &str,
        candidate: &str,
    ) -> Result<PathBuf, LatencyRunError> {
        run_memory_with(
            fixture,
            settings,
            baseline,
            candidate,
            TrialText::Retain,
            &mut |_| {},
        )
    }

    fn run_memory_with(
        fixture: &Fixture,
        settings: Settings,
        baseline: &str,
        candidate: &str,
        text: TrialText,
        progress: &mut (impl FnMut(Progress<'_>) + Send),
    ) -> Result<PathBuf, LatencyRunError> {
        let baseline = fake_latency(&fixture.root.join("baseline"), baseline);
        let candidate = fake_latency(&fixture.root.join("candidate"), candidate);
        run_drivers(fixture, settings, &baseline, &candidate, text, progress)
    }

    fn run_drivers(
        fixture: &Fixture,
        settings: Settings,
        baseline: &Driver,
        candidate: &Driver,
        text: TrialText,
        progress: &mut (impl FnMut(Progress<'_>) + Send),
    ) -> Result<PathBuf, LatencyRunError> {
        let out = fixture.root.join("run");
        let plan = Plan {
            corpus: &fixture.corpus,
            settings,
            baseline,
            candidate,
            margins: NO_MARGINS,
            text,
        };
        let mut launch = |_: &CancelToken| -> Result<ScriptedField, TargetError> {
            Err(TargetError::Protocol(
                "is never opened by a memory run".to_owned(),
            ))
        };
        run(&plan, &out, &mut launch, progress, &CancelToken::never())?;
        Ok(out)
    }

    /// A driver that runs a `steady` fake's job, then fails in teardown,
    /// before finishing the timeline that holds every trial.
    fn fails_in_teardown(fixture: &Fixture) -> Driver {
        const SCRIPT: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
'STEADY' "$@" || exit $?
timeline=$(sed -n 's/^  "timeline": "\(.*\)"$/\1/p' "$1")
mv "$timeline" "$timeline.part"
echo "failed in teardown" >&2
exit 1
"#;
        let steady = fake_latency(&fixture.root.join("steady"), "steady");
        let folder = fixture.root.join("teardown");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("aria-bench-driver");
        let script = SCRIPT.replace("STEADY", &steady.path().display().to_string());
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Driver::open(&path, &folder).unwrap()
    }

    fn cleaned(corpus: &Corpus) -> Depth {
        Depth::Cleaned {
            delivery: aria_bench_driver::Delivery::Streaming,
            application: None,
            names: corpus.vocabulary().into(),
        }
    }

    /// How the scripted field fails a trial.
    #[derive(Debug, Clone, Copy)]
    enum Failing {
        Unreceived,
        FocusLost,
        Unfocused,
    }

    /// A field that shows whichever fixture text the seal waits for, landed
    /// at `LANDED_NS`, except on the reset numbered `fails_at` across the
    /// whole run.
    struct ScriptedField {
        resets: Rc<Cell<u32>>,
        fails_at: Option<(u32, Failing)>,
    }

    impl Field for ScriptedField {
        fn pid(&self) -> u32 {
            FAKE_FIELD_PID
        }

        fn reset(&mut self) -> Result<(), TargetError> {
            self.resets.set(self.resets.get() + 1);
            match self.fails_at {
                Some((at, Failing::Unfocused)) if at == self.resets.get() => {
                    Err(TargetError::Focus)
                }
                Some(_) | None => Ok(()),
            }
        }

        fn seal(
            &mut self,
            _deadline: Instant,
            _cancel: &CancelToken,
            received: impl Fn(&str) -> bool,
        ) -> Result<Sealed, SealError> {
            match self.fails_at {
                Some((at, Failing::Unreceived)) if at == self.resets.get() => {
                    return Err(SealError::Unreceived);
                }
                Some((at, Failing::FocusLost)) if at == self.resets.get() => {
                    return Err(SealError::FocusLost);
                }
                Some(_) | None => {}
            }
            let text = ["words of a", "words of b"]
                .into_iter()
                .find(|text| received(text))
                .ok_or(SealError::Unreceived)?;
            Ok(Sealed {
                edits: vec![OutputEdit {
                    at_ns: LANDED_NS,
                    replaced: 0..0,
                    inserted: text.to_owned(),
                }],
                final_text: text.to_owned(),
            })
        }

        fn finish(self) -> Result<(), TargetError> {
            Ok(())
        }
    }

    struct FieldRun {
        out: PathBuf,
        report: Report,
        launches: u32,
        resets: u32,
        measure_only: Option<String>,
    }

    fn run_field(fixture: &Fixture, candidate: &str, fails_at: Option<(u32, Failing)>) -> FieldRun {
        run_field_with(fixture, candidate, fails_at, TrialText::Retain, 2)
    }

    /// A field run with as many repeats as a verdict needs.
    fn run_gated_field(fixture: &Fixture) -> FieldRun {
        run_field_with(fixture, "steady", None, TrialText::Retain, GATED_REPEATS)
    }

    /// Runs a field schedule with no leading silence, so every trial's
    /// words end at the same time after its origin.
    fn run_field_with(
        fixture: &Fixture,
        candidate: &str,
        fails_at: Option<(u32, Failing)>,
        text: TrialText,
        repeats: u32,
    ) -> FieldRun {
        let baseline = fake_field(&fixture.root.join("baseline"), "steady");
        let candidate = fake_field(&fixture.root.join("candidate"), candidate);
        let out = fixture.root.join("run");
        let plan = Plan {
            corpus: &fixture.corpus,
            settings: Settings {
                stride_samples: 1,
                repeats,
                ..settings(Output::Field)
            },
            baseline: &baseline,
            candidate: &candidate,
            margins: NO_MARGINS,
            text,
        };
        let resets = Rc::new(Cell::new(0));
        let mut launches = 0;
        let mut launch = |_: &CancelToken| -> Result<ScriptedField, TargetError> {
            launches += 1;
            Ok(ScriptedField {
                resets: Rc::clone(&resets),
                fails_at,
            })
        };
        let compared = run(&plan, &out, &mut launch, &mut |_| {}, &CancelToken::never()).unwrap();
        FieldRun {
            out,
            report: compared.report,
            launches,
            resets: resets.get(),
            measure_only: compared.measure_only,
        }
    }

    fn text_record(out: &Path) -> TextRecord {
        let record: RunFile =
            serde_json::from_slice(&fs::read(out.join(RUN_FILE)).unwrap()).unwrap();
        record.text
    }

    /// The files in `out` that hold what a trial typed.
    fn text_files(out: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".jsonl") || name.ends_with(".jsonl.part"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_run_that_retains_text_can_be_compared_again() {
        let fixture = fixture();
        // The candidate's first block stops on trial 1, leaving its timeline
        // as a part file.
        let run = run_field_with(
            &fixture,
            "steady",
            Some((5, Failing::Unreceived)),
            TrialText::Retain,
            2,
        );

        assert_eq!(text_record(&run.out), TextRecord::Retained);
        assert!(
            text_files(&run.out).contains(&"block-01-candidate.jsonl.part".to_owned()),
            "{:?}",
            text_files(&run.out)
        );
        let again = compare_run(&run.out, NO_MARGINS).unwrap().report;
        assert_eq!(again.product_failures, run.report.product_failures);
        assert_eq!(again.overall, run.report.overall);
    }

    #[test]
    fn a_run_without_retained_text_keeps_only_its_report() {
        let fixture = fixture();
        let run = run_field_with(
            &fixture,
            "steady",
            Some((5, Failing::Unreceived)),
            TrialText::Delete,
            2,
        );

        assert_eq!(text_files(&run.out), Vec::<String>::new());
        assert_eq!(text_record(&run.out), TextRecord::DeletedAfterReport);
        assert_eq!(run.report.product_failures, Sides::new(0, 1));
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(run.out.join(REPORT_FILE)).unwrap()).unwrap();
        assert_eq!(written["product"], "fail");
        let refused = compare_run(&run.out, NO_MARGINS);
        assert!(
            matches!(&refused, Err(LatencyRunError::Unrescorable(report)) if *report == run.out.join(REPORT_FILE)),
            "{refused:?}"
        );
    }

    #[test]
    fn a_run_that_fails_mid_block_deletes_the_text_its_blocks_left() {
        let fixture = fixture();
        let refused = run_memory_with(
            &fixture,
            settings(Output::Memory),
            "steady",
            "refuses-at-1",
            TrialText::Delete,
            &mut |_| {},
        );

        assert!(
            matches!(
                refused,
                Err(LatencyRunError::Driver(DriverError::Unsupported { .. }))
            ),
            "{refused:?}"
        );
        assert_eq!(text_files(&fixture.root.join("run")), Vec::<String>::new());
    }

    #[test]
    fn a_run_whose_scoring_failed_records_that_it_has_no_report() {
        let fixture = fixture();
        let out = fixture.root.join("run");
        // The report can't replace a folder in its place.
        let mut progress = |progress: Progress<'_>| {
            if matches!(progress, Progress::Ended { block: 3, .. }) {
                fs::create_dir(out.join(REPORT_FILE)).unwrap();
            }
        };

        let failed = run_memory_with(
            &fixture,
            settings(Output::Memory),
            "steady",
            "steady",
            TrialText::Delete,
            &mut progress,
        );

        assert!(
            matches!(&failed, Err(LatencyRunError::Io { path, .. }) if *path == out.join(REPORT_FILE)),
            "{failed:?}"
        );
        assert_eq!(text_files(&out), Vec::<String>::new());
        assert_eq!(text_record(&out), TextRecord::DeletedUnscored);
        let refused = compare_run(&out, NO_MARGINS);
        assert!(
            matches!(refused, Err(LatencyRunError::Unscored)),
            "{refused:?}"
        );
    }

    #[test]
    fn a_run_that_fails_to_delete_its_text_has_recorded_it_deleted() {
        let fixture = fixture();
        let out = fixture.root.join("run");
        // A memory block keeps no field file, and a folder in its place
        // can't be removed as one.
        let stuck = out.join("block-00-baseline.field.jsonl");
        let mut progress = |progress: Progress<'_>| {
            if matches!(progress, Progress::Ended { block: 3, .. }) {
                fs::create_dir(&stuck).unwrap();
            }
        };

        let failed = run_memory_with(
            &fixture,
            settings(Output::Memory),
            "steady",
            "steady",
            TrialText::Delete,
            &mut progress,
        );

        assert!(
            matches!(&failed, Err(LatencyRunError::Io { path, .. }) if *path == stuck),
            "{failed:?}"
        );
        assert_eq!(text_files(&out), ["block-00-baseline.field.jsonl"]);
        assert_eq!(text_record(&out), TextRecord::DeletedAfterReport);
        let refused = compare_run(&out, NO_MARGINS);
        assert!(
            matches!(&refused, Err(LatencyRunError::Unrescorable(report)) if report.is_file()),
            "{refused:?}"
        );
    }

    #[test]
    fn a_comparison_refuses_an_old_run_record_by_its_version() {
        let directory = tempfile::tempdir().unwrap();
        let old = json!({ "version": 1, "corpus": {}, "rescorable": true });
        fs::write(directory.path().join(RUN_FILE), old.to_string()).unwrap();

        let refused = compare_run(directory.path(), NO_MARGINS);

        assert!(
            matches!(refused, Err(LatencyRunError::Version(1))),
            "{refused:?}"
        );
    }

    #[test]
    fn a_comparison_refuses_a_run_scored_under_other_rules() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "steady").unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join(REPORT_FILE)).unwrap()).unwrap();
        assert_eq!(written["scoring"], json!(SCORING));
        let path = out.join(RUN_FILE);
        let mut record: RunFile = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record.scoring = SCORING + 1;
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

        let refused = compare_run(&out, NO_MARGINS);

        assert!(
            matches!(refused, Err(LatencyRunError::Scoring(found)) if found == SCORING + 1),
            "{refused:?}"
        );
    }

    #[test]
    fn a_comparison_refuses_blocks_naming_other_entries_or_files_outside_the_run() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "steady").unwrap();
        let path = out.join(RUN_FILE);
        let original = fs::read(&path).unwrap();
        let tampered: [fn(&mut BlockRecord); 4] = [
            |block| block.trials[0].entry = 2,
            |block| block.trials[0].id = "b".to_owned(),
            |block| block.timeline = "../block-00-baseline.jsonl".to_owned(),
            |block| block.field = Some("/etc/hosts".to_owned()),
        ];

        for tamper in tampered {
            let mut record: RunFile = serde_json::from_slice(&original).unwrap();
            tamper(&mut record.blocks[0]);
            fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

            let refused = compare_run(&out, NO_MARGINS);

            assert!(
                matches!(&refused, Err(LatencyRunError::Record { path: at, .. }) if *at == path),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_cancelled_run_deletes_the_text_its_blocks_left() {
        let fixture = fixture();
        let baseline = fake_field(&fixture.root.join("baseline"), "steady");
        let candidate = fake_field(&fixture.root.join("candidate"), "steady");
        let out = fixture.root.join("run");
        let plan = Plan {
            corpus: &fixture.corpus,
            settings: Settings {
                stride_samples: 1,
                ..settings(Output::Field)
            },
            baseline: &baseline,
            candidate: &candidate,
            margins: NO_MARGINS,
            text: TrialText::Delete,
        };
        let resets = Rc::new(Cell::new(0));
        let mut launch = |_: &CancelToken| -> Result<ScriptedField, TargetError> {
            Ok(ScriptedField {
                resets: Rc::clone(&resets),
                fails_at: None,
            })
        };
        let cancel = CancelToken::new();
        // The baseline's block has left its timeline and field file, and the
        // candidate's its part file, when the candidate's warm-up ends.
        let mut progress = |progress: Progress<'_>| {
            if matches!(progress, Progress::Trial { block: 1, .. }) {
                cancel.cancel();
            }
        };

        let cancelled = run(&plan, &out, &mut launch, &mut progress, &cancel);

        assert!(
            matches!(
                cancelled,
                Err(LatencyRunError::Driver(DriverError::Cancelled))
            ),
            "{cancelled:?}"
        );
        assert_eq!(text_files(&out), Vec::<String>::new());
    }

    fn ended(out: &Path) -> Vec<Ended> {
        let record: RunFile =
            serde_json::from_slice(&fs::read(out.join(RUN_FILE)).unwrap()).unwrap();
        record.blocks.into_iter().map(|block| block.ended).collect()
    }

    #[test]
    fn a_memory_run_reports_measurements_and_never_gates() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "slow").unwrap();

        let compared = compare_run(&out, NO_MARGINS).unwrap();

        let record: RunFile =
            serde_json::from_slice(&fs::read(out.join(RUN_FILE)).unwrap()).unwrap();
        assert_eq!(record.blocks.len(), 4);
        assert!(
            record
                .blocks
                .iter()
                .all(|block| block.ended == Ended::Complete)
        );
        assert_eq!(record.alignments.len(), 2);
        let report = &compared.report;
        assert_eq!(
            (report.invalid, report.product_failures),
            (Sides::new(0, 0), Sides::new(0, 0))
        );
        assert_eq!(report.schedule.verdict, Verdict::Pass);
        let (Reading::Latency(Rank::Reached(baseline)), Reading::Latency(Rank::Reached(candidate))) =
            (report.checks[0].baseline, report.checks[0].candidate)
        else {
            panic!("both builds reached p50: {report:?}");
        };
        assert_eq!(candidate - baseline, 100_000_000);
        assert!(report.checks.iter().all(|check| check.verdict.is_none()));
        assert_eq!(report.overall, Overall::Measured);
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join(REPORT_FILE)).unwrap()).unwrap();
        assert_eq!(written["overall"], "measured");
        assert_eq!(written["margins"]["word_p50_ms"], json!(null));
        assert_eq!(written["output"], "memory");
        assert_eq!(written["comparisons"], json!(["exact"]));
        // The fake drivers record no marks, so each landed word, three in
        // each of two entries, repeated twice, is unsplit.
        let stages = &written["stages"]["split"]["candidate"];
        assert_eq!(
            [&stages["split"], &stages["merged"], &stages["unsplit"]],
            [&json!(0), &json!(0), &json!(12)]
        );
        assert_eq!(
            stages["stages"][0],
            json!({ "stage": "replay", "p50_ms": null, "p90_ms": null })
        );
        assert_eq!(stages["stages"].as_array().map(Vec::len), Some(12));
    }

    #[test]
    fn complete_delivery_splits_no_word_into_stages() {
        let fixture = fixture();
        let complete = Settings {
            depth: Depth::Pipeline {
                delivery: aria_bench_driver::Delivery::Complete,
                application: None,
            },
            ..settings(Output::Memory)
        };
        let out = run_memory(&fixture, complete, "steady", "steady").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.stages, StageSplit::NotApplicable);
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join(REPORT_FILE)).unwrap()).unwrap();
        assert_eq!(written["stages"], json!("not_applicable"));
    }

    fn diagnostics_of(out: &Path) -> serde_json::Value {
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join(REPORT_FILE)).unwrap()).unwrap();
        written["diagnostics"].clone()
    }

    #[test]
    fn a_report_carries_readings_no_check_reads() {
        let fixture = fixture();
        let unpadded = Settings {
            stride_samples: 1,
            ..settings(Output::Memory)
        };
        // Words end 62.5, 187.5 and 312.5 ms after the origin at one second.
        // The baseline lands at 1.1 s, the candidate at 3 s, and the
        // candidate's trial 1 never gets ready, in each of its two blocks.
        let out = run_memory(&fixture, unpadded, "early", "unready-at-1").unwrap();

        let diagnostics = diagnostics_of(&out);
        let sides = |baseline, candidate| json!({ "baseline": baseline, "candidate": candidate });
        let ms = |ms: f64| json!({ "ms": ms });
        assert_eq!(diagnostics["first_word_p50"], sides(ms(37.5), ms(1_937.5)));
        assert_eq!(
            diagnostics["final_edit_p50"],
            sides(ms(-212.5), ms(1_687.5))
        );
        assert_eq!(diagnostics["startup_p50"], sides(ms(50.0), ms(50.0)));
        assert_eq!(diagnostics["daemon"], json!("not_applicable"));
        assert_eq!(diagnostics["negative_latencies"], sides(json!(8), json!(0)));
        assert_eq!(diagnostics["ambiguous"], sides(json!(0), json!(0)));
        assert_eq!(diagnostics["pairs"], json!(2));
        assert_eq!(
            diagnostics["invalid_percent"],
            sides(json!(0.0), json!(50.0))
        );
        assert_eq!(diagnostics["invalid_difference_points"], json!(50.0));
        let outcomes = |out: &Path| {
            diagnostics_of(out)["warm_ups"]
                .as_array()
                .unwrap()
                .iter()
                .map(|warm_up| (warm_up["side"].clone(), warm_up["outcome"].clone()))
                .collect::<Vec<_>>()
        };
        let heard = |side: &str| (json!(side), json!("heard"));
        assert_eq!(
            outcomes(&out),
            [
                heard("baseline"),
                heard("candidate"),
                heard("candidate"),
                heard("baseline")
            ]
        );

        let fixture = self::fixture();
        let out = run_with(&fixture, "steady", "warm-up-fails").unwrap();
        let failed = (json!("candidate"), json!("failed"));
        assert_eq!(
            outcomes(&out),
            [heard("baseline"), failed.clone(), failed, heard("baseline")]
        );
    }

    #[test]
    fn a_report_times_whole_recordings_and_the_first_finalized_text() {
        let fixture = fixture();
        let unpadded = Settings {
            stride_samples: 1,
            ..settings(Output::Memory)
        };
        // From the press at one second and the release at two, the baseline
        // types at 2.8 and 3 s after finalizing at 2.5 s, 1,450 ms after
        // capture got ready at 1.05 s. The candidate types once at 3 s and
        // records no finalized text.
        let out = run_memory(&fixture, unpadded, "in-two", "steady").unwrap();

        let diagnostics = diagnostics_of(&out);
        let sides = |baseline, candidate| json!({ "baseline": baseline, "candidate": candidate });
        let ms = |ms: f64| json!({ "ms": ms });
        assert_eq!(
            diagnostics["press_to_first_text_p50"],
            sides(ms(1_800.0), ms(2_000.0))
        );
        assert_eq!(
            diagnostics["press_to_last_text_p50"],
            sides(ms(2_000.0), ms(2_000.0))
        );
        assert_eq!(
            diagnostics["release_to_last_text_p50"],
            sides(ms(1_000.0), ms(1_000.0))
        );
        assert_eq!(
            diagnostics["ready_to_first_finalized_p50"],
            sides(ms(1_450.0), json!("empty"))
        );
    }

    #[test]
    fn a_driver_that_fails_mid_block_fails_its_trial_and_invalidates_the_rest() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "fails-at-1").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.product_failures, Sides::new(0, 2));
        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.product.verdict, Verdict::Fail);
        assert_eq!(report.schedule.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn a_driver_that_panics_mid_block_fails_its_trial() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "crashes-at-1").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert!(matches!(ended(&out)[1], Ended::Crashed { .. }));
        assert_eq!(report.product_failures, Sides::new(0, 2));
        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.product.verdict, Verdict::Fail);
    }

    #[test]
    fn a_driver_that_fails_its_warm_up_fails_the_first_trial_of_its_block() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "fails-at-0").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.product_failures, Sides::new(0, 2));
        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.product.verdict, Verdict::Fail);
    }

    #[test]
    fn a_warm_up_recorded_as_failed_fails_the_first_trial_of_its_block() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "warm-up-fails").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.product_failures, Sides::new(0, 2));
        assert_eq!(report.invalid, Sides::new(0, 0));
        assert_eq!(report.product.verdict, Verdict::Fail);
    }

    #[test]
    fn a_trial_sent_late_is_invalid() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "late-at-1").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.product_failures, Sides::new(0, 0));
        assert_eq!(report.schedule.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn a_trial_whose_capture_never_got_ready_is_invalid() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "unready-at-1").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.product_failures, Sides::new(0, 0));
    }

    #[test]
    fn a_press_that_lets_out_other_words_than_the_run_asked_for_fails_the_product() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "owner-only-at-1").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.product_failures, Sides::new(0, 2));
        assert_eq!(report.invalid, Sides::new(0, 0));
    }

    #[test]
    fn only_a_daemon_run_can_pass_only_the_owners_voice() {
        let fixture = fixture();
        let own_voice = Settings {
            own_voice: Some(aria_bench_driver::OwnVoice {
                speaker_model: "/models/speaker.onnx".into(),
                segmentation_model: "/models/segmentation.onnx".into(),
                profiles_dir: "/speakers".into(),
            }),
            ..settings(Output::Memory)
        };

        let refused = run_memory(&fixture, own_voice, "steady", "steady");

        assert!(matches!(refused, Err(LatencyRunError::OwnVoiceNeedsDaemon)));
    }

    #[test]
    fn a_daemon_run_refuses_the_depths_its_daemon_cannot_host() {
        let fixture = fixture();
        let vocabulary = Depth::Vocabulary {
            delivery: aria_bench_driver::Delivery::Streaming,
            application: None,
            names: fixture.corpus.vocabulary().into(),
        };
        for depth in [vocabulary, cleaned(&fixture.corpus)] {
            let daemon = Settings {
                depth,
                runner: RunnerKind::Daemon,
                model: Some(PathBuf::from("/models/fake")),
                device: Some(Device::Cpu),
                ..settings(Output::Field)
            };

            let refused = run_memory(&fixture, daemon, "steady", "steady");

            assert!(
                matches!(refused, Err(LatencyRunError::DaemonNeedsPipeline(_))),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_trial_replayed_with_other_leading_silence_is_invalid() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "padded-at-1").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.product_failures, Sides::new(0, 0));
    }

    #[test]
    fn a_trial_the_driver_rejected_is_invalid_not_a_product_failure() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "rejected-at-1").unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.product_failures, Sides::new(0, 0));
        assert_eq!(report.schedule.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn a_comparison_refuses_an_alignment_changed_since_the_run() {
        let fixture = fixture();
        let out = run_with(&fixture, "steady", "steady").unwrap();
        let entry = &fixture.corpus.entries()[1];
        align(
            &fixture.corpus_folder,
            "b",
            &entry.audio_sha256,
            "another aligner",
            Comparison::Exact,
        );

        let refused = compare_run(&out, NO_MARGINS);

        assert!(
            matches!(&refused, Err(LatencyRunError::AlignmentChanged(id)) if id == "b"),
            "{refused:?}"
        );
    }

    #[test]
    fn a_run_names_the_entries_without_an_alignment_before_running() {
        let fixture = fixture();
        fs::remove_file(fixture.corpus_folder.join("alignments/b.json")).unwrap();

        let refused = run_with(&fixture, "steady", "steady");

        assert!(
            matches!(&refused, Err(LatencyRunError::MissingAlignments(ids)) if ids == &["b"]),
            "{refused:?}"
        );
        assert!(!fixture.root.join("run").exists());
    }

    #[test]
    fn a_run_refuses_entries_too_long_to_replay_before_running() {
        let fixture = fixture();
        let longest = u32::try_from(aria_bench_driver::LONGEST_ENTRY.as_millis()).unwrap();
        let settings = Settings {
            release_delay_ms: longest,
            ..settings(Output::Memory)
        };

        let refused = run_memory(&fixture, settings, "steady", "steady");

        assert!(
            matches!(&refused, Err(LatencyRunError::Unfit(ids)) if ids == &["a", "b"]),
            "{refused:?}"
        );
        assert!(!fixture.root.join("run").exists());
    }

    #[test]
    fn a_cleaned_run_refuses_entries_without_a_written_reference_before_running() {
        let fixture = fixture();
        let settings = Settings {
            depth: cleaned(&fixture.corpus),
            ..settings(Output::Memory)
        };

        let refused = run_memory(&fixture, settings, "steady", "steady");

        assert!(
            matches!(&refused, Err(LatencyRunError::MissingWritten(ids)) if ids == &["a", "b"]),
            "{refused:?}"
        );
        assert!(!fixture.root.join("run").exists());
    }

    #[test]
    fn a_cleaned_run_without_written_references_only_measures() {
        let fixture = fixture();
        let run = run_gated_field(&fixture);
        assert_eq!(run.report.overall, Overall::Judged(Verdict::Pass));
        let path = run.out.join(RUN_FILE);
        let mut record: RunFile = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record.settings.depth = cleaned(&fixture.corpus);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        assert_eq!(report.overall, Overall::Measured);
    }

    #[test]
    fn a_run_refuses_a_chunk_no_driver_replays_before_running() {
        let fixture = fixture();
        let stall = canonical_samples(aria_bench_driver::REPLAY_STALL);
        let settings = Settings {
            chunk_samples: u32::try_from(stall).unwrap(),
            ..settings(Output::Memory)
        };

        let refused = run_memory(&fixture, settings, "steady", "steady");

        assert!(
            matches!(
                refused,
                Err(LatencyRunError::InvalidJob(JobError::Invalid(_)))
            ),
            "{refused:?}"
        );
        assert!(!fixture.root.join("run").exists());
    }

    #[test]
    fn a_driver_that_fails_after_its_last_trial_fails_that_trial() {
        let fixture = fixture();
        let baseline = fake_latency(&fixture.root.join("baseline"), "steady");
        let candidate = fails_in_teardown(&fixture);
        let out = run_drivers(
            &fixture,
            settings(Output::Memory),
            &baseline,
            &candidate,
            TrialText::Retain,
            &mut |_| {},
        )
        .unwrap();

        let report = compare_run(&out, NO_MARGINS).unwrap().report;

        assert!(matches!(ended(&out)[1], Ended::Failed { .. }));
        assert_eq!(report.product_failures, Sides::new(0, 2));
        assert_eq!(report.invalid, Sides::new(0, 0));
    }

    #[test]
    fn a_run_refuses_a_receipt_wait_past_the_longest_entry() {
        let fixture = fixture();
        let settings = Settings {
            receipt_ms: u64::MAX,
            ..settings(Output::Field)
        };

        let refused = run_memory(&fixture, settings, "steady", "steady");

        assert!(
            matches!(refused, Err(LatencyRunError::Receipt(u64::MAX))),
            "{refused:?}"
        );
        assert!(!fixture.root.join("run").exists());
    }

    fn reading_of(report: &Report, measure: Measure) -> [Reading; 2] {
        let check = report
            .checks
            .iter()
            .find(|check| check.measure == measure)
            .unwrap();
        [check.baseline, check.candidate]
    }

    #[test]
    fn a_field_run_scores_each_trial_against_its_written_reference() {
        let mut fixture = fixture();
        let manifest: String = fixture
            .corpus
            .entries()
            .iter()
            .map(|entry| {
                corpus::Line {
                    written: Some(format!("Words of {}.", entry.id)),
                    ..corpus::Line::new(entry.path.clone(), &entry.spoken)
                }
                .encode()
                .unwrap()
            })
            .collect();
        fs::write(fixture.corpus_folder.join(corpus::MANIFEST), manifest).unwrap();
        fixture.corpus = Corpus::load(&fixture.corpus_folder).unwrap();
        // These spoken forms don't write the new references, so they can no
        // longer claim `exact`.
        for entry in fixture.corpus.entries() {
            align(
                &fixture.corpus_folder,
                &entry.id,
                &entry.audio_sha256,
                "test",
                Comparison::CaseFolded,
            );
        }

        let run = run_gated_field(&fixture);

        // The field types `words of ID`: one case error in three words, and
        // the closing mark missing.
        assert_eq!(
            reading_of(&run.report, Measure::WrittenCase),
            [Reading::Percent(100.0 / 3.0); 2]
        );
        assert_eq!(
            reading_of(&run.report, Measure::WrittenMarks),
            [Reading::Percent(100.0); 2]
        );
        let gate = run
            .report
            .checks
            .iter()
            .find(|check| check.measure == Measure::WrittenCase)
            .unwrap();
        assert!(gate.required);
        assert_eq!(gate.verdict, Some(Verdict::Pass));
    }

    #[test]
    fn a_field_run_times_words_on_the_fields_clock() {
        let fixture = fixture();
        let run = run_gated_field(&fixture);

        let compared = compare_run(&run.out, NO_MARGINS).unwrap();

        assert!(
            ended(&run.out)
                .iter()
                .all(|ended| *ended == Ended::Complete)
        );
        assert_eq!(run.launches, 1);
        let report = &compared.report;
        assert_eq!(
            (report.invalid, report.product_failures),
            (Sides::new(0, 0), Sides::new(0, 0))
        );
        let spoken_end = 1_000_000_000 + 5_000 * super::super::SAMPLE_NANOS;
        let finish = Reading::Latency(Rank::Reached(
            i64::try_from(LANDED_NS - spoken_end).unwrap(),
        ));
        assert_eq!(reading_of(report, Measure::FinishP50), [finish, finish]);
        assert_eq!(report.overall, Overall::Judged(Verdict::Pass));
        let unset = compare_run(&run.out, Margins::default()).unwrap().report;
        assert_eq!(unset.overall, Overall::Measured);
        assert_eq!(compared.output, Output::Field);
        assert!(run.out.join("block-00-baseline.field.jsonl").exists());
    }

    #[test]
    fn a_field_run_with_fewer_repeats_than_a_verdict_needs_only_measures() {
        let fixture = fixture();

        let run = run_field(&fixture, "steady", None);

        assert_eq!(run.report.overall, Overall::Measured);
        assert!(
            run.report
                .checks
                .iter()
                .all(|check| check.verdict.is_none())
        );
        let reason = run.measure_only.unwrap();
        assert!(reason.contains("2 repeats"), "{reason}");
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(run.out.join(REPORT_FILE)).unwrap()).unwrap();
        assert_eq!(written["measure_only"], json!(reason));
    }

    #[test]
    fn a_seal_that_times_out_fails_its_trial_and_stops_the_block() {
        let fixture = fixture();
        // The candidate's first block resets the field for its warm-up,
        // then for trial 1, after the baseline's three resets.
        let run = run_field(&fixture, "steady", Some((5, Failing::Unreceived)));

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        assert_eq!(ended(&run.out)[1], Ended::Unreceived { trial: 1 });
        assert_eq!(report.product_failures, Sides::new(0, 1));
        assert_eq!(report.invalid, Sides::new(2, 3));
        assert_eq!(report.product.verdict, Verdict::Fail);
        assert_eq!((run.launches, run.resets), (1, 5));
    }

    #[test]
    fn a_field_that_lost_focus_invalidates_its_trial_and_types_no_more() {
        let fixture = fixture();
        let run = run_field(&fixture, "steady", Some((5, Failing::FocusLost)));

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        assert!(matches!(
            ended(&run.out)[1],
            Ended::Untrusted { trial: 1, .. }
        ));
        assert_eq!(ended(&run.out)[2..], [Ended::Unrun, Ended::Unrun]);
        assert_eq!(report.product_failures, Sides::new(0, 0));
        assert_eq!(report.invalid, Sides::new(2, 4));
        assert_eq!(
            report.invalid_reasons,
            Sides::new(
                BTreeMap::from([(Invalidity::Unrun, 2)]),
                BTreeMap::from([(Invalidity::Unrun, 2), (Invalidity::FieldUntrusted, 2)]),
            )
        );
        assert_eq!(report.schedule.verdict, Verdict::Inconclusive);
        assert_eq!(
            report.identity.reason.as_deref(),
            Some("2 of 4 blocks recorded no driver settings")
        );
        assert_eq!((run.launches, run.resets), (1, 5));
        assert_eq!(
            diagnostics_of(&run.out)["unrun"],
            json!({ "baseline": 2, "candidate": 2 })
        );
    }

    #[test]
    fn a_field_without_focus_at_reset_stops_its_block_before_typing() {
        let fixture = fixture();
        let run = run_field(&fixture, "steady", Some((5, Failing::Unfocused)));

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        assert!(matches!(
            &ended(&run.out)[1],
            Ended::Untrusted { trial: 1, reason } if reason.contains("keyboard focus")
        ));
        let sealed = fs::read_to_string(run.out.join("block-01-candidate.field.jsonl")).unwrap();
        assert_eq!(sealed.lines().count(), 1, "only the warm-up was typed");
        assert_eq!(report.product_failures, Sides::new(0, 0));
        assert_eq!(report.invalid, Sides::new(2, 4));
    }

    #[test]
    fn builds_that_ran_on_other_devices_never_pass() {
        let fixture = fixture();
        let run = run_field(&fixture, "on-gpu", None);

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        assert_eq!(report.invalid, Sides::new(0, 0));
        assert_eq!(report.identity.verdict, Verdict::Inconclusive);
        assert_eq!(
            report.identity.reason.as_deref(),
            Some("blocks differ in device")
        );
    }

    #[test]
    fn builds_that_ran_through_other_runners_never_pass() {
        let fixture = fixture();
        let run = run_field(&fixture, "daemon-runner", None);

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        assert_eq!(report.invalid, Sides::new(0, 0));
        assert_eq!(report.identity.verdict, Verdict::Inconclusive);
    }

    /// A field run whose every block hosts a daemon.
    fn run_daemon(fixture: &Fixture, text: TrialText) -> Compared {
        let baseline = fake_field(&fixture.root.join("baseline"), "steady");
        let candidate = fake_field(&fixture.root.join("candidate"), "steady");
        let plan = Plan {
            corpus: &fixture.corpus,
            settings: Settings {
                model: Some(PathBuf::from("/models/fake")),
                device: Some(Device::Cpu),
                runner: RunnerKind::Daemon,
                stride_samples: 1,
                repeats: 2,
                ..settings(Output::Field)
            },
            baseline: &baseline,
            candidate: &candidate,
            margins: NO_MARGINS,
            text,
        };
        let mut launch = |_: &CancelToken| -> Result<ScriptedField, TargetError> {
            Ok(ScriptedField {
                resets: Rc::default(),
                fails_at: None,
            })
        };
        let out = fixture.root.join("run");
        run(&plan, &out, &mut launch, &mut |_| {}, &CancelToken::never()).unwrap()
    }

    fn sandboxes(out: &Path) -> Vec<PathBuf> {
        fs::read_dir(out)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension() == Some(OsStr::new("home")))
            .collect()
    }

    #[test]
    fn a_daemon_run_hosts_each_block_in_its_own_sandbox_and_splits_its_startup() {
        let fixture = fixture();

        let compared = run_daemon(&fixture, TrialText::Retain);

        let out = fixture.root.join("run");
        let report = &compared.report;
        assert_eq!(
            report.product_failures,
            Sides::new(0, 0),
            "HOME was each sandbox"
        );
        assert_eq!(report.identity.verdict, Verdict::Pass);
        let homes = sandboxes(&out);
        assert_eq!(homes.len(), 4, "{homes:?}");
        assert!(
            homes
                .iter()
                .all(|home| home.join("settings.toml").is_file())
        );
        assert!(matches!(
            report.diagnostics.daemon,
            DaemonSplit::Split { .. }
        ));
        assert!(diagnostics_of(&out)["daemon"]["split"]["request_p50"].is_object());
    }

    #[test]
    fn a_daemon_run_deletes_its_sandboxes_with_the_trial_text() {
        let fixture = fixture();

        run_daemon(&fixture, TrialText::Delete);

        assert_eq!(sandboxes(&fixture.root.join("run")), Vec::<PathBuf>::new());
    }

    #[test]
    fn builds_of_other_profiles_never_pass() {
        let fixture = fixture();
        let run = run_field(&fixture, "debug-build", None);

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        assert_eq!(report.invalid, Sides::new(0, 0));
        assert_eq!(report.identity.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn a_driver_that_posts_for_another_trial_breaks_its_block() {
        let fixture = fixture();
        let run = run_field(&fixture, "wrong-posted", None);

        let report = compare_run(&run.out, NO_MARGINS).unwrap().report;

        let ended = ended(&run.out);
        assert!(matches!(ended[1], Ended::Broken { .. }), "{ended:?}");
        assert_eq!(ended[2..], [Ended::Unrun, Ended::Unrun]);
        assert_eq!(report.invalid, Sides::new(2, 4));
        assert_eq!(report.product_failures, Sides::new(0, 0));
        assert_eq!(run.launches, 1);
    }

    /// Types into a real field: needs an idle desktop, Accessibility
    /// permission for the terminal running the test, a driver built at
    /// `ARIA_BENCH_DRIVER`, and that driver's default parakeet model.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "types into a real field; requires an idle desktop, a trusted terminal and a built driver"]
    fn a_real_driver_types_a_field_run_into_the_target() {
        let fixture = fixture();
        let path = PathBuf::from(std::env::var("ARIA_BENCH_DRIVER").expect("ARIA_BENCH_DRIVER"));
        let home = PathBuf::from(std::env::var("HOME").expect("HOME"));
        let driver = Driver::open(&path, &home).unwrap();
        let out = fixture.root.join("run");
        let plan = Plan {
            corpus: &fixture.corpus,
            settings: Settings {
                backend: "parakeet".to_owned(),
                ..settings(Output::Field)
            },
            baseline: &driver,
            candidate: &driver,
            margins: NO_MARGINS,
            text: TrialText::Retain,
        };

        run(
            &plan,
            &out,
            &mut super::super::target::Target::launch,
            &mut |_| {},
            &CancelToken::never(),
        )
        .unwrap();

        assert!(ended(&out).iter().all(|ended| *ended == Ended::Complete));
        let report = compare_run(&out, NO_MARGINS).unwrap().report;
        assert_eq!(
            (report.invalid, report.product_failures),
            (Sides::new(0, 0), Sides::new(0, 0))
        );
    }
}
