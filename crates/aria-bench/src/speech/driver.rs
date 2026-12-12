use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aria_bench_driver::progress::ProgressReader;
use aria_bench_driver::{
    DriverExit, Job, JobError, Outcome, Partial, ReadoutError, ReadoutFile, ReadoutHeader,
    ReadoutLine, part_path, read_partial, read_readout_for, write_job,
};
use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::process::{Bounds, Capture, RunError, WaitOutcome, run_until};
use aria_testkit::artifact::{ArtifactError, fingerprint, system_build};

use super::results::millis;

const LOAD_ALLOWANCE: Duration = Duration::from_secs(120);
// The driver needs time for file I/O between entries and to publish the final readout.
const ENTRY_OVERHEAD: Duration = Duration::from_secs(5);
const AUDIO_ALLOWANCE: u32 = 10;
const MAX_RESTARTS: usize = 3;
const STDERR_TAIL: usize = 1024 * 1024;
/// Cap the deadline so it fits in an Instant.
const MAX_ATTEMPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug)]
pub struct Driver {
    path: PathBuf,
    label: String,
    home: PathBuf,
    identity: Identity,
    load_allowance: Duration,
    entry_overhead: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    sha256: String,
    libraries: BTreeMap<String, String>,
    system: String,
}

#[derive(Debug)]
pub struct Transcribed {
    /// Includes model loading and restarts.
    pub wall: Duration,
    pub stalls: usize,
    pub stderr_tails: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    Exited(ExitStatus),
    Stalled(Duration),
}

impl fmt::Display for Ending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(status) => write!(f, "driver {status}"),
            Self::Stalled(window) => write!(f, "driver made no progress within {window:?}"),
        }
    }
}

impl Driver {
    pub fn open(path: &Path, home: &Path) -> Result<Self, DriverError> {
        let refused = |reason: &str| DriverError::NotExecutable {
            path: path.to_owned(),
            reason: reason.to_owned(),
        };
        if !path.is_absolute() {
            return Err(refused("the path is not absolute"));
        }
        if !home.is_absolute() {
            return Err(refused("its home is not an absolute path"));
        }
        let metadata = fs::metadata(path).map_err(|error| refused(&error.to_string()))?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(refused("it is not an executable file"));
        }
        let label = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .ok_or_else(|| refused("its folder has no UTF-8 name to label it"))?
            .to_owned();
        Ok(Self {
            path: path.to_owned(),
            label,
            home: home.to_owned(),
            identity: Identity::read(path)?,
            load_allowance: LOAD_ALLOWANCE,
            entry_overhead: ENTRY_OVERHEAD,
        })
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn sha256(&self) -> &str {
        &self.identity.sha256
    }

    pub fn system(&self) -> &str {
        &self.identity.system
    }

    pub fn libraries(&self) -> &BTreeMap<String, String> {
        &self.identity.libraries
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Supply durations in entry order. Recovery skips the interrupted entry and marks
    /// it as failed.
    pub fn transcribe(
        &self,
        job: &Job,
        audio: &[Duration],
        mut progress: impl FnMut(&str) + Send,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DriverError> {
        if audio.len() != job.entries().len() {
            return Err(DriverError::AudioLengths {
                entries: job.entries().len(),
                lengths: audio.len(),
            });
        }
        let started = Instant::now();
        let folder = job.readout().parent().ok_or_else(|| DriverError::Io {
            path: job.readout().to_owned(),
            source: io::Error::from(io::ErrorKind::InvalidInput),
        })?;
        let scratch = tempfile::Builder::new()
            .prefix(".attempts-")
            .tempdir_in(folder)
            .map_err(|source| DriverError::Io {
                path: folder.to_owned(),
                source,
            })?;
        let mut merged: Option<Merged> = None;
        let mut stderr_tails = Vec::new();
        let mut done = 0;
        let mut restarts = 0;
        let mut stalls = 0;
        let merged = loop {
            self.check_unchanged()?;
            let attempt = job.with_entries(
                job.entries()[done..].to_vec(),
                scratch.path().join(format!("readout-{restarts}.jsonl")),
            )?;
            let job_file = scratch.path().join(format!("job-{restarts}.json"));
            write_job(&job_file, &attempt)?;
            let ids: Vec<&str> = attempt.ids().collect();
            let ended = self.attempt(&job_file, &ids, &audio[done..], &mut progress, cancel)?;
            let ending = match ended.verdict {
                Verdict::Unsupported => {
                    return Err(DriverError::Unsupported {
                        stderr_tail: ended.stderr,
                    });
                }
                Verdict::Complete => {
                    stderr_tails.push(ended.stderr);
                    let readout = read_readout_for(attempt.readout(), attempt.ids())?;
                    break Merged::join(merged, readout.header, readout.lines)?;
                }
                Verdict::Failed(status) => {
                    stderr_tails.push(ended.stderr);
                    return Err(DriverError::Failed {
                        ending: Ending::Exited(status),
                        stderr_tails,
                    });
                }
                Verdict::Stopped(ending) => {
                    stderr_tails.push(ended.stderr);
                    ending
                }
            };
            let partial = partial_readout(&attempt, &ids)?;
            // A crash before the header cannot identify a failed entry.
            let Some(header) = partial.header else {
                return Err(DriverError::Failed {
                    ending,
                    stderr_tails,
                });
            };
            let answered = partial.lines.len();
            let mut joined = Merged::join(merged.take(), header, partial.lines)?;
            let Some(stopped_on) = ids.get(answered) else {
                break joined;
            };
            tracing::warn!(entry = stopped_on, %ending, restarts, "driver attempt stopped");
            joined.lines.push(ReadoutLine {
                id: (*stopped_on).to_owned(),
                text: String::new(),
                outcome: Outcome::Failed(ending.to_string()),
            });
            if matches!(ending, Ending::Stalled(_)) {
                stalls += 1;
            }
            done += answered + 1;
            if done == job.entries().len() {
                break joined;
            }
            merged = Some(joined);
            if restarts == MAX_RESTARTS {
                return Err(DriverError::Failed {
                    ending,
                    stderr_tails,
                });
            }
            restarts += 1;
        };
        let mut writer = ReadoutFile::create(job.readout())?.start(&merged.header)?;
        for line in &merged.lines {
            writer.push(line)?;
        }
        writer.finish()?;
        Ok(Transcribed {
            wall: started.elapsed(),
            stalls,
            stderr_tails,
        })
    }

    fn window(&self, audio: &[Duration], completed: usize) -> Duration {
        let overhead = if completed == 0 {
            self.load_allowance
        } else {
            self.entry_overhead
        };
        let pending = audio.get(completed).copied().unwrap_or_default();
        overhead.saturating_add(pending.saturating_mul(AUDIO_ALLOWANCE))
    }

    /// A rebuilt driver mid-job would mix two builds into one readout.
    fn check_unchanged(&self) -> Result<(), DriverError> {
        if Identity::read(&self.path)? != self.identity {
            return Err(DriverError::Changed {
                path: self.path.clone(),
            });
        }
        Ok(())
    }

    fn attempt(
        &self,
        job_file: &Path,
        ids: &[&str],
        audio: &[Duration],
        progress: &mut (impl FnMut(&str) + Send),
        cancel: &CancelToken,
    ) -> Result<Attempt, DriverError> {
        let mut command = Command::new(&self.path);
        command.arg(job_file).env_clear().env("HOME", &self.home);
        let timeout = (0..=audio.len())
            .map(|completed| self.window(audio, completed))
            .fold(Duration::ZERO, Duration::saturating_add);
        let bounds = Bounds {
            timeout: timeout.min(MAX_ATTEMPT),
            stdout: Capture::KeepTail(0),
            stderr: Capture::KeepTail(STDERR_TAIL),
        };
        let mut lines = ProgressReader::new(ids);
        let mut completed = 0;
        let mut window = self.window(audio, completed);
        let deadline_ms = AtomicU64::new(millis(window));
        let origin = Instant::now();
        let stalled = || millis(origin.elapsed()) > deadline_ms.load(Ordering::Relaxed);
        let ended = run_until(&mut command, &[], bounds, cancel, stalled, |bytes| {
            lines.push(bytes, |id| {
                completed += 1;
                window = self.window(audio, completed);
                deadline_ms.store(
                    millis(origin.elapsed().saturating_add(window)),
                    Ordering::Relaxed,
                );
                progress(id);
            });
        })
        .map_err(|source| match source {
            RunError::Cancelled => DriverError::Cancelled,
            source => DriverError::Run {
                path: self.path.clone(),
                source,
            },
        })?;
        let stderr = String::from_utf8_lossy(&ended.stderr).into_owned();
        let verdict = match ended.outcome {
            WaitOutcome::Cancelled if cancel.is_cancelled() => return Err(DriverError::Cancelled),
            WaitOutcome::Cancelled | WaitOutcome::TimedOut => {
                Verdict::Stopped(Ending::Stalled(window))
            }
            WaitOutcome::Exited(status) => match status.code().map(DriverExit::try_from) {
                Some(Ok(DriverExit::Complete)) => Verdict::Complete,
                Some(Ok(DriverExit::Failed | DriverExit::Usage)) => Verdict::Failed(status),
                Some(Ok(DriverExit::Unsupported)) => Verdict::Unsupported,
                Some(Err(_)) | None => Verdict::Stopped(Ending::Exited(status)),
            },
        };
        Ok(Attempt { verdict, stderr })
    }
}

impl Identity {
    fn read(path: &Path) -> Result<Self, DriverError> {
        let hash = |path: &Path| {
            fingerprint(path).map_err(|source| DriverError::Hash {
                path: path.to_owned(),
                source,
            })
        };
        let folder = path.parent().ok_or_else(|| DriverError::NotExecutable {
            path: path.to_owned(),
            reason: "it has no folder".to_owned(),
        })?;
        let io = |source| DriverError::Io {
            path: folder.to_owned(),
            source,
        };
        let mut libraries = BTreeMap::new();
        for entry in fs::read_dir(folder).map_err(io)? {
            let entry = entry.map_err(io)?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.ends_with(".dylib") || name.ends_with(".so") || name.contains(".so.") {
                libraries.insert(name, hash(&entry.path())?);
            }
        }
        Ok(Self {
            sha256: hash(path)?,
            libraries,
            system: system_build().map_err(DriverError::System)?,
        })
    }
}

fn partial_readout(attempt: &Job, ids: &[&str]) -> Result<Partial, DriverError> {
    let path = part_path(attempt.readout());
    let partial = match read_partial(&path) {
        Ok(partial) => partial,
        Err(ReadoutError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(Partial {
                header: None,
                lines: Vec::new(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    let mismatch = |reason: String| ReadoutError::Mismatch {
        path: path.clone(),
        reason,
    };
    if partial.lines.len() > ids.len() {
        return Err(mismatch(format!(
            "{} lines for {} entries",
            partial.lines.len(),
            ids.len()
        ))
        .into());
    }
    if let Some((line, id)) = partial
        .lines
        .iter()
        .zip(ids)
        .find(|(line, id)| line.id != **id)
    {
        return Err(mismatch(format!("{} where {id} was due", line.id)).into());
    }
    Ok(partial)
}

struct Attempt {
    verdict: Verdict,
    stderr: String,
}

enum Verdict {
    Complete,
    Failed(ExitStatus),
    Unsupported,
    Stopped(Ending),
}

struct Merged {
    header: ReadoutHeader,
    lines: Vec<ReadoutLine>,
}

impl Merged {
    fn join(
        earlier: Option<Self>,
        header: ReadoutHeader,
        lines: Vec<ReadoutLine>,
    ) -> Result<Self, DriverError> {
        let Some(mut merged) = earlier else {
            return Ok(Self { header, lines });
        };
        let load_ms = merged.header.load_ms.saturating_add(header.load_ms);
        if (ReadoutHeader { load_ms, ..header })
            != (ReadoutHeader {
                load_ms,
                ..merged.header.clone()
            })
        {
            return Err(DriverError::Inconsistent);
        }
        merged.header.load_ms = load_ms;
        merged.lines.extend(lines);
        Ok(merged)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("driver {} can't run: {reason}", path.display())]
    NotExecutable { path: PathBuf, reason: String },

    #[error("failed to read the OS build")]
    System(#[source] ArtifactError),
    #[error("failed to hash {}", path.display())]
    Hash {
        path: PathBuf,
        #[source]
        source: ArtifactError,
    },

    #[error("driver {} or a library beside it changed during the run; run again", path.display())]
    Changed { path: PathBuf },

    #[error("{lengths} audio lengths for {entries} entries")]
    AudioLengths { entries: usize, lengths: usize },

    #[error("the driver does not support this job: {}", stderr_tail.trim())]
    Unsupported { stderr_tail: String },

    #[error("{ending}: {}", stderr_tails.last().map_or("", |tail| tail.trim()))]
    Failed {
        ending: Ending,
        stderr_tails: Vec<String>,
    },

    #[error("the driver was cancelled")]
    Cancelled,

    #[error("the driver's readout is malformed")]
    Malformed(#[from] ReadoutError),

    #[error("a restarted driver reported another build, model, or condition")]
    Inconsistent,

    #[error("the job can't be written")]
    Job(#[from] JobError),

    #[error("failed to run driver {}", path.display())]
    Run {
        path: PathBuf,
        #[source]
        source: RunError,
    },

    #[error("failed to use {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[cfg(test)]
impl Driver {
    pub(crate) fn on_system(mut self, system: &str) -> Self {
        self.identity.system = system.to_owned();
        self
    }
}

#[cfg(test)]
pub(crate) fn fake(folder: &Path) -> Driver {
    const SCRIPT: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
job="$1"
backend=$(sed -n 's/^    "backend": "\(.*\)",$/\1/p' "$job")
model=$(sed -n 's/^    "model": "\(.*\)",$/\1/p' "$job")
readout=$(sed -n 's/^  "readout": "\(.*\)"$/\1/p' "$job")
entries=$(sed -n '/^  "entries": \[$/,/^  \],$/s/^    "\(.*\)",\{0,1\}$/\1/p' "$job")
case "$backend" in
  unsupported) echo "no such backend" >&2; exit 3 ;;
  model-only) grep -q '^  "depth": "model",$' "$job" || { echo "no such depth" >&2; exit 3; } ;;
  failing) echo "model failed to load" >&2; exit 1 ;;
  crashing) echo "panicked while loading" >&2; exit 101 ;;
  environment) env >&2; exit 1 ;;
esac
device=cpu
case "$readout" in
  */readout-0.jsonl) ;;
  *) [ "$backend" = drifting ] && device=gpu ;;
esac
part="$readout.part"
printf '{"schema":READOUT_SCHEMA,"build":{"label":"fake","commit":"0000000","dirty":false,"version":"0.0.0"},"model":{"path":"%s","files":[]},"device":"%s","language":"en","writing":null,"stride_ms":null,"load_ms":5}\n' "$model" "$device" > "$part"
for entry in $entries; do
  id=$(basename "$entry" .wav)
  case "$id" in
    crash-*) echo "panicked at $id" >&2; exit 101 ;;
    liar-*) printf '{"id":"someone-else","text":"","outcome":"heard"}\n' >> "$part"; exit 101 ;;
    stall-*) echo "stalling at $id" >&2; sleep 30 ;;
    chatty-*) i=0; while [ $i -lt 600 ]; do echo "loading layer $i"; sleep 0.05; i=$((i+1)); done ;;
    nap-*) sleep 1 ;;
  esac
  printf '{"id":"%s","text":"words of %s","outcome":"heard"}\n' "$id" "$id" >> "$part"
  echo "$id"
done
ln "$part" "$readout" && rm "$part"
"#;
    fs::create_dir_all(folder).unwrap();
    let path = folder.join("aria-bench-driver");
    let script = SCRIPT.replace(
        "READOUT_SCHEMA",
        &aria_bench_driver::READOUT_SCHEMA.to_string(),
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    Driver::open(&path, folder).unwrap()
}

#[cfg(test)]
mod tests {
    use aria_bench_driver::{Depth, Engine};

    use super::*;

    fn job(directory: &Path, backend: &str, ids: &[&str]) -> Job {
        Job::new(
            Depth::Model,
            Engine {
                backend: backend.to_owned(),
                model: Some(directory.join("model")),
                device: None,
                language: None,
                python: None,
            },
            ids.iter()
                .map(|id| directory.join(format!("{id}.wav")))
                .collect(),
            directory.join("readout.jsonl"),
        )
        .unwrap()
    }

    fn transcribe(driver: &Driver, job: &Job) -> Result<Transcribed, DriverError> {
        let silent = vec![Duration::ZERO; job.entries().len()];
        driver.transcribe(job, &silent, |_| {}, &CancelToken::never())
    }

    fn fake_in_tempdir() -> (tempfile::TempDir, Driver) {
        let directory = tempfile::tempdir().unwrap();
        let driver = fake(&directory.path().join("HEAD"));
        (directory, driver)
    }

    fn impatient(overhead: Duration) -> (tempfile::TempDir, Driver) {
        let (directory, mut driver) = fake_in_tempdir();
        driver.load_allowance = overhead;
        driver.entry_overhead = overhead;
        (directory, driver)
    }

    fn outcomes(job: &Job) -> Vec<(String, Outcome)> {
        read_readout_for(job.readout(), job.ids())
            .unwrap()
            .lines
            .into_iter()
            .map(|line| (line.id, line.outcome))
            .collect()
    }

    fn heard(id: &str) -> (String, Outcome) {
        (id.to_owned(), Outcome::Heard)
    }

    fn failed(id: &str, reason: &str) -> (String, Outcome) {
        (id.to_owned(), Outcome::Failed(reason.to_owned()))
    }

    #[test]
    fn a_complete_run_forwards_each_progress_line() {
        let (directory, driver) = fake_in_tempdir();
        let job = job(directory.path(), "fake", &["a", "b"]);
        let mut seen = Vec::new();

        let transcribed = driver
            .transcribe(
                &job,
                &[Duration::ZERO; 2],
                |id| seen.push(id.to_owned()),
                &CancelToken::never(),
            )
            .unwrap();

        assert_eq!(seen, ["a", "b"]);
        assert_eq!(transcribed.stderr_tails.len(), 1, "one attempt");
        assert_eq!(outcomes(&job), [heard("a"), heard("b")]);
        assert_eq!(driver.label(), "HEAD");
    }

    #[test]
    fn a_crash_fails_its_entry_and_the_driver_restarts_from_the_next() {
        let (directory, driver) = fake_in_tempdir();
        let job = job(directory.path(), "fake", &["a", "crash-b", "c", "crash-d"]);

        let transcribed = transcribe(&driver, &job).unwrap();

        let readout = read_readout_for(job.readout(), job.ids()).unwrap();
        assert_eq!(transcribed.stderr_tails.len(), 2, "two attempts");
        assert_eq!(readout.header.load_ms, 2 * 5, "two attempts loaded");
        assert_eq!(readout.lines[2].text, "words of c");
        assert_eq!(
            outcomes(&job),
            [
                heard("a"),
                failed("crash-b", "driver exit status: 101"),
                heard("c"),
                failed("crash-d", "driver exit status: 101"),
            ]
        );
        assert_eq!(
            transcribed.stderr_tails,
            ["panicked at crash-b\n", "panicked at crash-d\n"]
        );
    }

    #[test]
    fn a_late_stall_gets_only_the_pending_entrys_budget_and_keeps_its_stderr() {
        let (directory, mut driver) = impatient(Duration::from_millis(500));
        driver.load_allowance = Duration::from_secs(2);
        let job = job(directory.path(), "fake", &["a", "stall-b", "c"]);
        let audio = [
            Duration::from_secs(10),
            Duration::from_millis(25),
            Duration::from_secs(20),
        ];
        let transcribed = driver
            .transcribe(&job, &audio, |_| {}, &CancelToken::never())
            .unwrap();

        assert_eq!(
            outcomes(&job),
            [
                heard("a"),
                failed("stall-b", "driver made no progress within 750ms"),
                heard("c"),
            ]
        );
        assert_eq!(transcribed.stderr_tails[0], "stalling at stall-b\n");
        assert_eq!(transcribed.stalls, 1);
    }

    #[test]
    fn the_first_window_covers_loading_and_the_first_entry() {
        let (directory, driver) = impatient(Duration::from_millis(500));
        let job = job(directory.path(), "fake", &["nap-a"]);

        transcribe(&driver, &job).unwrap();
        let rushed = outcomes(&job);
        fs::remove_file(job.readout()).unwrap();
        driver
            .transcribe(
                &job,
                &[Duration::from_millis(200)],
                |_| {},
                &CancelToken::never(),
            )
            .unwrap();

        assert_eq!(
            rushed,
            [failed("nap-a", "driver made no progress within 500ms")]
        );
        assert_eq!(outcomes(&job), [heard("nap-a")]);
    }

    #[test]
    fn lines_that_are_no_entry_id_neither_count_nor_reach_progress() {
        let (directory, driver) = impatient(Duration::from_millis(500));
        let job = job(directory.path(), "fake", &["chatty-a", "b"]);
        let mut seen = Vec::new();

        driver
            .transcribe(
                &job,
                &[Duration::ZERO; 2],
                |id| seen.push(id.to_owned()),
                &CancelToken::never(),
            )
            .unwrap();

        assert_eq!(seen, ["b"]);
        assert_eq!(
            outcomes(&job),
            [
                failed("chatty-a", "driver made no progress within 500ms"),
                heard("b"),
            ]
        );
    }

    #[test]
    fn a_crash_before_the_header_fails_the_job_and_blames_no_entry() {
        let (directory, driver) = fake_in_tempdir();
        let job = job(directory.path(), "crashing", &["a", "b"]);

        let failed = transcribe(&driver, &job);

        assert!(
            matches!(&failed, Err(DriverError::Failed { ending: Ending::Exited(status), stderr_tails })
                if status.code() == Some(101) && stderr_tails == &["panicked while loading\n"]),
            "{failed:?}"
        );
        assert!(!job.readout().exists());
    }

    #[test]
    fn a_restart_that_reports_another_device_is_inconsistent() {
        let (directory, driver) = fake_in_tempdir();
        let job = job(directory.path(), "drifting", &["a", "crash-b", "c"]);

        let drifted = transcribe(&driver, &job);

        assert!(
            matches!(drifted, Err(DriverError::Inconsistent)),
            "{drifted:?}"
        );
    }

    #[test]
    fn a_partial_readout_that_answers_another_entry_is_malformed() {
        let (directory, driver) = fake_in_tempdir();
        let job = job(directory.path(), "fake", &["liar-a", "b"]);

        let lied = transcribe(&driver, &job);

        assert!(matches!(lied, Err(DriverError::Malformed(_))), "{lied:?}");
    }

    #[test]
    fn a_fourth_crash_fails_the_job_with_every_attempts_stderr() {
        let (directory, driver) = fake_in_tempdir();
        let ids = ["crash-a", "crash-b", "crash-c", "crash-d", "e"];
        let job = job(directory.path(), "fake", &ids);

        let failed = transcribe(&driver, &job);

        let Err(DriverError::Failed { stderr_tails, .. }) = &failed else {
            panic!("the job failed: {failed:?}");
        };
        let expected: Vec<String> = ids[..4]
            .iter()
            .map(|id| format!("panicked at {id}\n"))
            .collect();
        assert_eq!(stderr_tails, &expected);
        assert!(!job.readout().exists());
    }

    #[test]
    fn exit_three_is_unsupported_and_exit_one_fails_with_its_stderr() {
        let (directory, driver) = fake_in_tempdir();

        let unsupported = transcribe(&driver, &job(directory.path(), "unsupported", &["a"]));
        let failing = transcribe(&driver, &job(directory.path(), "failing", &["a"]));

        assert!(
            matches!(&unsupported, Err(DriverError::Unsupported { stderr_tail }) if stderr_tail.contains("no such backend")),
            "{unsupported:?}"
        );
        assert!(
            matches!(&failing, Err(DriverError::Failed { stderr_tails, .. }) if stderr_tails == &["model failed to load\n"]),
            "{failing:?}"
        );
    }

    #[test]
    fn the_driver_gets_only_its_home_from_the_environment() {
        let (directory, driver) = fake_in_tempdir();

        let shown = transcribe(&driver, &job(directory.path(), "environment", &["a"]));

        let Err(DriverError::Failed { stderr_tails, .. }) = &shown else {
            panic!("the fake printed its environment and failed: {shown:?}");
        };
        let stderr_tail = &stderr_tails[0];
        let names: Vec<&str> = stderr_tail
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .collect();
        assert!(stderr_tail.contains(&format!("HOME={}", driver.home().display())));
        assert!(
            names
                .iter()
                .all(|name| ["HOME", "PATH", "PWD", "SHLVL", "_"].contains(name)),
            "{names:?}"
        );
    }

    #[test]
    fn a_driver_rebuilt_after_opening_fails_the_job() {
        let (directory, driver) = fake_in_tempdir();
        let mut script =
            fs::read_to_string(directory.path().join("HEAD/aria-bench-driver")).unwrap();
        script.push_str("# rebuilt\n");
        fs::write(directory.path().join("HEAD/aria-bench-driver"), script).unwrap();

        let changed = transcribe(&driver, &job(directory.path(), "fake", &["a"]));

        assert!(
            matches!(changed, Err(DriverError::Changed { .. })),
            "{changed:?}"
        );
    }

    #[test]
    fn a_cancelled_run_stops_the_driver_and_writes_no_readout() {
        let (directory, driver) = fake_in_tempdir();
        let job = job(directory.path(), "fake", &["a", "stall-b"]);
        let cancel = CancelToken::new();

        let cancelled = driver.transcribe(&job, &[Duration::ZERO; 2], |_| cancel.cancel(), &cancel);

        assert!(
            matches!(cancelled, Err(DriverError::Cancelled)),
            "{cancelled:?}"
        );
        assert!(!job.readout().exists());
    }

    #[test]
    fn a_relative_or_plain_file_is_no_driver() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("plain");
        fs::write(&plain, "").unwrap();

        for path in [Path::new("aria-bench-driver"), plain.as_path()] {
            assert!(matches!(
                Driver::open(path, directory.path()),
                Err(DriverError::NotExecutable { .. })
            ));
        }
    }
}
