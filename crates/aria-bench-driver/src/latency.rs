use std::collections::HashSet;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aria_kit::audio::canonical_samples;
use serde::{Deserialize, Serialize};

use crate::job::{check_absolute, check_schema, read_job_file, write_job_file};
use crate::sealed::{self, Coverage, LineError, Lines, Reserved, SealError, part_path};
use crate::{
    Build, Delivery, Depth, Device, Engine, JobError, LATENCY_JOB_SCHEMA, LONGEST_ENTRY,
    ModelIdentity, Outcome, TIMELINE_SCHEMA, Writing,
};

/// Capture ends when replay sends nothing for this long, so every chunk must
/// be shorter.
pub const REPLAY_STALL: Duration = Duration::from_secs(10);

/// Replays each trial's audio on a schedule and records when its text arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LatencyJobFile")]
pub struct LatencyJob {
    kind: Kind,
    schema: u32,
    depth: Depth,
    engine: Engine,
    #[serde(skip_serializing_if = "Runner::is_pipeline")]
    runner: Runner,
    output: Output,
    #[serde(flatten)]
    pacing: Pacing,
    trials: Vec<LatencyTrial>,
    /// Where the driver writes its timeline. It must not exist yet.
    timeline: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Latency,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LatencyJobFile {
    #[serde(rename = "kind")]
    _kind: Kind,
    schema: u32,
    depth: Depth,
    engine: Engine,
    #[serde(default)]
    runner: Runner,
    output: Output,
    origin: Origin,
    release_delay_ms: u32,
    chunk_samples: u32,
    trials: Vec<LatencyTrial>,
    timeline: PathBuf,
}

impl TryFrom<LatencyJobFile> for LatencyJob {
    type Error = JobError;

    fn try_from(file: LatencyJobFile) -> Result<Self, JobError> {
        check_schema(file.schema, LATENCY_JOB_SCHEMA)?;
        Self::new(
            file.depth,
            file.engine,
            file.runner,
            file.output,
            Pacing {
                origin: file.origin,
                release_delay_ms: file.release_delay_ms,
                chunk_samples: file.chunk_samples,
            },
            file.trials,
            file.timeline,
        )
    }
}

/// How a latency block reaches the product.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Runner {
    /// Through the pipeline the driver builds.
    #[default]
    Pipeline,
    /// Through a daemon the driver hosts in the sandbox `home`. The daemon
    /// reads its home from `HOME`, so the driver must run with `HOME` there.
    /// With `own_voice`, the daemon passes only the owner's voice.
    Daemon {
        home: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        own_voice: Option<OwnVoice>,
    },
}

/// What a daemon needs to pass only the owner's voice, as its speaker
/// settings name them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnVoice {
    pub speaker_model: PathBuf,
    pub segmentation_model: PathBuf,
    /// The enrolled voices, the owner's among them.
    pub profiles_dir: PathBuf,
}

impl OwnVoice {
    fn paths(&self) -> [&Path; 3] {
        [
            &self.speaker_model,
            &self.segmentation_model,
            &self.profiles_dir,
        ]
    }
}

impl Runner {
    pub const fn kind(&self) -> RunnerKind {
        match self {
            Self::Pipeline => RunnerKind::Pipeline,
            Self::Daemon { .. } => RunnerKind::Daemon,
        }
    }

    const fn is_pipeline(&self) -> bool {
        matches!(self, Self::Pipeline)
    }
}

/// Which runner timed a block. Absent from what older drivers wrote, which
/// only ran the pipeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerKind {
    #[default]
    Pipeline,
    Daemon,
}

impl RunnerKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pipeline => "pipeline",
            Self::Daemon => "daemon",
        }
    }
}

/// Where the driver delivers a trial's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    /// Records each successful insertion call, without an app.
    Memory,
    /// Types into the focused text field through the platform's delivery,
    /// in step with the bench over stdin and stdout.
    Field,
    /// Copies each trial's whole text to the general pasteboard through the
    /// platform's delivery, in step with the bench, which reads it back and
    /// clears it.
    Clipboard,
}

impl Output {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Field => "field",
            Self::Clipboard => "clipboard",
        }
    }

    /// What the output holds once a trial made `attempts`: every
    /// insertion in order, or the text the clipboard took last.
    pub fn final_text(self, attempts: &[TimelineAttempt]) -> String {
        match self {
            Self::Memory | Self::Field => attempts
                .iter()
                .filter(|attempt| attempt.outcome == AttemptOutcome::Inserted)
                .map(|attempt| attempt.text.as_str())
                .collect(),
            Self::Clipboard => attempts
                .iter()
                .rfind(|attempt| attempt.outcome == AttemptOutcome::Copied)
                .map(|attempt| attempt.text.clone())
                .unwrap_or_default(),
        }
    }
}

/// When a trial's replay timeline starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Just before the driver starts the press.
    Press,
    /// When capture is ready for audio.
    Capture,
}

/// How a trial's audio reaches capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pacing {
    pub origin: Origin,
    /// Release comes this long after the end of the padded audio.
    pub release_delay_ms: u32,
    pub chunk_samples: u32,
}

impl Pacing {
    /// The sample at which capture closes, for padded audio ending at `end`.
    pub fn release(self, end: u64) -> u64 {
        let delay = Duration::from_millis(u64::from(self.release_delay_ms));
        end.saturating_add(canonical_samples(delay))
    }

    /// Whether `samples` of audio after `padding_samples` of silence, then
    /// the release delay, fit in the longest recording a driver replays.
    pub fn fits(self, padding_samples: u64, samples: u64) -> bool {
        self.release(padding_samples.saturating_add(samples)) <= canonical_samples(LONGEST_ENTRY)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyTrial {
    pub trial: u64,
    /// A canonical 16 kHz mono WAV.
    pub audio: PathBuf,
    /// Silence replayed before the audio.
    pub padding_samples: u64,
}

impl LatencyJob {
    pub fn new(
        depth: Depth,
        engine: Engine,
        runner: Runner,
        output: Output,
        pacing: Pacing,
        trials: Vec<LatencyTrial>,
        timeline: PathBuf,
    ) -> Result<Self, JobError> {
        let job = Self {
            kind: Kind::Latency,
            schema: LATENCY_JOB_SCHEMA,
            depth,
            engine,
            runner,
            output,
            pacing,
            trials,
            timeline,
        };
        job.validate()?;
        Ok(job)
    }

    pub const fn depth(&self) -> &Depth {
        &self.depth
    }

    pub const fn engine(&self) -> &Engine {
        &self.engine
    }

    pub const fn runner(&self) -> &Runner {
        &self.runner
    }

    pub const fn output(&self) -> Output {
        self.output
    }

    pub const fn pacing(&self) -> Pacing {
        self.pacing
    }

    pub fn trials(&self) -> &[LatencyTrial] {
        &self.trials
    }

    pub fn timeline(&self) -> &Path {
        &self.timeline
    }

    fn validate(&self) -> Result<(), JobError> {
        if self.trials.is_empty() {
            return Err(JobError::Invalid("it lists no trials".to_owned()));
        }
        if self.depth == Depth::Model {
            return Err(JobError::Invalid(
                "the model depth decodes whole recordings, so it has no latency".to_owned(),
            ));
        }
        if self.pacing.chunk_samples == 0 {
            return Err(JobError::Invalid("chunks hold no samples".to_owned()));
        }
        if u64::from(self.pacing.chunk_samples) >= canonical_samples(REPLAY_STALL) {
            return Err(JobError::Invalid(format!(
                "a chunk of {} samples outlasts the {}s capture waits for audio",
                self.pacing.chunk_samples,
                REPLAY_STALL.as_secs()
            )));
        }
        if let Runner::Daemon { .. } = self.runner {
            validate_daemon(&self.engine, self.output)?;
        }
        if self.output == Output::Clipboard && self.depth.delivery() != Some(Delivery::Complete) {
            return Err(JobError::Invalid(
                "the clipboard takes a press's whole text, so it needs complete delivery"
                    .to_owned(),
            ));
        }
        let audio = self.trials.iter().map(|trial| trial.audio.as_path());
        let sandbox: Vec<&Path> = match &self.runner {
            Runner::Pipeline => Vec::new(),
            Runner::Daemon { home, own_voice } => std::iter::once(home.as_path())
                .chain(own_voice.iter().flat_map(OwnVoice::paths))
                .collect(),
        };
        check_absolute(
            audio.chain([self.timeline.as_path()]).chain(sandbox),
            &self.engine,
            &self.depth,
        )?;
        let mut seen = HashSet::new();
        if let Some(trial) = self.trials.iter().find(|trial| !seen.insert(trial.trial)) {
            return Err(JobError::Invalid(format!("trial {} repeats", trial.trial)));
        }
        Ok(())
    }
}

/// A daemon reads its engine from its sandbox's settings, which hold only
/// what the job names, and it delivers only through the platform.
fn validate_daemon(engine: &Engine, output: Output) -> Result<(), JobError> {
    if output == Output::Memory {
        return Err(JobError::Invalid(
            "a daemon block delivers through the platform, so it has no memory output".to_owned(),
        ));
    }
    if engine.model.is_none() {
        return Err(JobError::Invalid(
            "a daemon block needs its model named, since its sandbox holds none".to_owned(),
        ));
    }
    if engine.device.is_none() {
        return Err(JobError::Invalid(
            "a daemon block needs its device named, since a daemon picks its own by another rule"
                .to_owned(),
        ));
    }
    Ok(())
}

pub fn write_latency_job(path: &Path, job: &LatencyJob) -> Result<(), JobError> {
    write_job_file(path, job)
}

pub fn read_latency_job(path: &Path) -> Result<LatencyJob, JobError> {
    LatencyJob::try_from(read_job_file::<LatencyJobFile>(path, LATENCY_JOB_SCHEMA)?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    pub header: TimelineHeader,
    pub trials: Vec<TimelineTrial>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimelineHeader {
    pub clock: TimelineClock,
    pub build: Build,
    #[serde(default)]
    pub runner: RunnerKind,
    /// The Cargo profile the driver was built with: `debug` or `release`.
    pub profile: String,
    pub model: ModelIdentity,
    pub device: Device,
    pub language: String,
    pub writing: Option<Writing>,
    /// How the press streamed: `agreement` or `native`, or `none` when it
    /// decoded the whole recording at release.
    pub strategy: String,
    /// The decoder's stride. An engine that hears whole recordings has none.
    pub stride_ms: Option<u32>,
    /// Includes all work before the first trial.
    pub load_ms: u64,
    /// What a daemon block that passed only the owner's voice heard voices
    /// with. `None` for every other block, and from older drivers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_voice: Option<OwnVoiceIdentity>,
}

/// The content of what [`OwnVoice`] names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnVoiceIdentity {
    pub speaker_model: ModelIdentity,
    pub segmentation_model: ModelIdentity,
    pub profiles: ModelIdentity,
}

/// The clock every nanosecond time in a timeline reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimelineClock {
    #[serde(rename = "CLOCK_UPTIME_RAW")]
    UptimeRaw,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimelineTrial {
    pub trial: u64,
    /// Sample 0 of the padded audio is due here. A capture-origin trial
    /// whose capture never got ready records when the press started.
    pub origin_ns: u64,
    pub padding_samples: u64,
    /// `None` when capture never started.
    pub ready_ns: Option<u64>,
    /// `None` when capture ended before release.
    pub release_ns: Option<u64>,
    pub ended_ns: u64,
    /// The most any chunk went out after it was due, or after readiness for
    /// a chunk due before it.
    pub late_ns: u64,
    pub chunks: u64,
    /// Each send of chunks to capture, in order.
    pub chunk_sends: Vec<ChunkSend>,
    pub outcome: TrialOutcome,
    /// What memory delivery inserted, each at the time its sink took the
    /// text, inside that insertion's attempt, or each copy to the clipboard
    /// as it replaced the last. Empty for a field.
    pub edits: Vec<OutputEdit>,
    /// Every insertion call delivery made, refused ones included.
    pub attempts: Vec<TimelineAttempt>,
    /// The marks the product emitted from just before the press to its end,
    /// in time order. An attempt mark is none of them: its layout is on the
    /// attempt it started.
    pub marks: Vec<TimelineMark>,
    /// Marks the driver did not keep: those past the trial's cap, and those
    /// it could not read.
    pub marks_dropped: u64,
}

/// How a trial ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcome {
    Heard,
    NoSpeech,
    /// The product failed, while starting the trial's delivery too.
    Failed(String),
    /// The driver refused the trial's input, so the product never heard it.
    Rejected(String),
}

impl From<Outcome> for TrialOutcome {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Heard => Self::Heard,
            Outcome::NoSpeech => Self::NoSpeech,
            Outcome::Failed(reason) => Self::Failed(reason),
        }
    }
}

/// One send of replayed audio to capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkSend {
    /// The feed position after the send, in samples, padding included.
    pub end: u64,
    pub sent_ns: u64,
}

/// One mark the product emitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimelineMark {
    /// When the emitting thread recorded it.
    pub at_ns: u64,
    pub kind: MarkKind,
}

/// The boundary a mark says was crossed, and what crossed it. Words are
/// ordinals in the press's finalized words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum MarkKind {
    /// The daemon's handler decoded the Start.
    Requested,
    /// The daemon's dictation actor took the Start.
    Dispatched,
    /// The press's blocking job began.
    Running,
    /// The press claimed the microphone and its executor accepted it.
    Claimed,
    /// The press's words pass under `admission`.
    Admitting { admission: Admission },
    /// Readers can read the recording through `end`, in samples.
    Available { end: u64 },
    /// The decoder finalized `segment`, holding `words`.
    Finalized { segment: u64, words: Vec<u32> },
    /// `segment` left the hearing queue.
    Dequeued { segment: u64 },
    /// The gate released `words`.
    Released { words: Vec<u32> },
    /// A correction pass started on `words`.
    CorrectionStarted { words: Vec<u32> },
    /// The correction pass on `words` ended.
    CorrectionEnded { words: Vec<u32> },
    /// `words` wait for more context before correction can finish them.
    Held { words: Vec<u32> },
    /// Text written from `words` reached the first sink as `piece`.
    /// `per_word` says whether `words` pair one for one, in order, with the
    /// words correction started from.
    Sink {
        piece: u64,
        words: Vec<u32>,
        per_word: bool,
    },
    /// The pipeline timed `phase` as it logs it: how long the phase took,
    /// and how long after the recording ended it finished.
    PhaseTimed {
        phase: Phase,
        elapsed_ms: u64,
        after_recording_ms: Option<u64>,
    },
    /// The press's execution ended `elapsed_ms` after it began, as the
    /// pipeline logs it.
    ExecutionTimed { elapsed_ms: u64 },
}

/// Which words a press let out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
    /// Only words in turns judged the owner's, or too short to judge.
    OwnerOnly,
    Everyone,
    /// Every word spoken over audio that held speech.
    Spoken,
}

/// A part of a press the pipeline times itself and logs as a completed
/// dictation stage. Not a bench stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Recording,
    Transcription,
    Delivery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimelineAttempt {
    pub start_ns: u64,
    pub end_ns: u64,
    pub text: String,
    /// Where the product placed each piece in `text`. `None` when it named
    /// no layout for this call.
    pub layout: Option<Vec<PlacedPiece>>,
    pub outcome: AttemptOutcome,
}

/// Where one piece's text sits in its attempt's text, in bytes. The spaces
/// the cursor adds between pieces belong to none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacedPiece {
    pub piece: u64,
    #[serde(with = "pair")]
    pub bytes: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Inserted,
    Copied,
    /// Why delivery refused the text.
    Refused(String),
}

/// One change to the text a trial's output holds, as the driver recorded it
/// for memory and the clipboard, or as the field target saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputEdit {
    pub at_ns: u64,
    /// UTF-16 units of the text before the edit.
    #[serde(with = "pair")]
    pub replaced: Range<usize>,
    pub inserted: String,
}

/// Ranges read `[start, end]`, as field edits are written elsewhere.
mod pair {
    use std::ops::Range;

    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        range: &Range<usize>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        [range.start, range.end].serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Range<usize>, D::Error> {
        let [start, end] = <[usize; 2]>::deserialize(deserializer)?;
        if start > end {
            return Err(D::Error::custom(format!(
                "range [{start}, {end}] is reversed"
            )));
        }
        Ok(start..end)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TimelineError {
    #[error("timeline {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("timeline schema {found} is not the schema {TIMELINE_SCHEMA} this build reads")]
    Unsupported { found: u32 },
    #[error("timeline {path} line {line} is malformed: {source}")]
    Malformed {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("timeline {path} line {line} is cut off")]
    Torn { path: PathBuf, line: usize },
    #[error("timeline {path} line {line} records events out of time order")]
    Disordered { path: PathBuf, line: usize },
    #[error("timeline {path} does not answer its job: {reason}")]
    Mismatch { path: PathBuf, reason: String },
    #[error("timeline {path} could not take a line: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

impl From<LineError> for TimelineError {
    fn from(error: LineError) -> Self {
        match error {
            LineError::Io { path, source } => Self::Io { path, source },
            LineError::Unsupported { found } => Self::Unsupported { found },
            LineError::Malformed { path, line, source } => Self::Malformed { path, line, source },
            LineError::Torn { path, line } => Self::Torn { path, line },
        }
    }
}

impl From<SealError> for TimelineError {
    fn from(error: SealError) -> Self {
        match error {
            SealError::Io { path, source } => Self::Io { path, source },
            SealError::Encode { path, source } => Self::Encode { path, source },
        }
    }
}

/// Reserve the output before loading the model so path errors fail early.
pub struct TimelineFile(Reserved);

impl TimelineFile {
    pub fn create(path: &Path) -> Result<Self, TimelineError> {
        Ok(Self(Reserved::create(path)?))
    }

    pub fn start(self, header: &TimelineHeader) -> Result<TimelineWriter, TimelineError> {
        Ok(TimelineWriter(self.0.start(TIMELINE_SCHEMA, header)?))
    }
}

pub struct TimelineWriter(Lines);

impl TimelineWriter {
    pub fn push(&mut self, trial: &TimelineTrial) -> Result<(), TimelineError> {
        Ok(self.0.push(trial)?)
    }

    pub fn finish(self) -> Result<(), TimelineError> {
        Ok(self.0.finish()?)
    }
}

/// Reads a finished timeline that records `trials` in order, each with its
/// edits and attempts in time order.
pub fn read_timeline_for(
    path: &Path,
    trials: impl IntoIterator<Item = u64>,
) -> Result<Timeline, TimelineError> {
    read_lines(path, trials, Coverage::Complete)?.ok_or_else(|| TimelineError::Mismatch {
        path: path.to_owned(),
        reason: "it has no header".to_owned(),
    })
}

/// The trials a driver that stopped had recorded in the part file beside
/// `timeline`, in order. A line the stop cut off is left out. `None` when the
/// driver wrote no header.
pub fn read_partial_timeline_for(
    timeline: &Path,
    trials: impl IntoIterator<Item = u64>,
) -> Result<Option<Timeline>, TimelineError> {
    read_lines(&part_path(timeline), trials, Coverage::Prefix)
}

fn read_lines(
    path: &Path,
    trials: impl IntoIterator<Item = u64>,
    coverage: Coverage,
) -> Result<Option<Timeline>, TimelineError> {
    let mismatch = |reason| TimelineError::Mismatch {
        path: path.to_owned(),
        reason,
    };
    let mut due = trials.into_iter();
    let read = sealed::read_lines(
        path,
        TIMELINE_SCHEMA,
        coverage,
        |line, trial: &TimelineTrial| {
            let expected = due
                .next()
                .ok_or_else(|| mismatch(format!("unexpected trial {}", trial.trial)))?;
            if trial.trial != expected {
                return Err(mismatch(format!(
                    "trial {} where {expected} was due",
                    trial.trial
                )));
            }
            let in_order = trial.edits.is_sorted_by_key(|edit| edit.at_ns)
                && trial.attempts.is_sorted_by_key(|attempt| attempt.start_ns)
                && trial
                    .attempts
                    .iter()
                    .all(|attempt| attempt.start_ns <= attempt.end_ns)
                && trial.marks.is_sorted_by_key(|mark| mark.at_ns)
                && trial
                    .chunk_sends
                    .is_sorted_by_key(|send| (send.sent_ns, send.end));
            if !in_order {
                return Err(TimelineError::Disordered {
                    path: path.to_owned(),
                    line,
                });
            }
            Ok(())
        },
    )?;
    let Some((header, trials)) = read else {
        return Ok(None);
    };
    if coverage == Coverage::Complete
        && let Some(trial) = due.next()
    {
        return Err(mismatch(format!("missing trial {trial}")));
    }
    Ok(Some(Timeline { header, trials }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Delivery, read_job};

    fn engine() -> Engine {
        Engine {
            backend: "parakeet".to_owned(),
            model: None,
            device: None,
            language: None,
            python: None,
        }
    }

    fn pipeline() -> Depth {
        Depth::Pipeline {
            delivery: Delivery::Streaming,
            application: None,
        }
    }

    fn pacing() -> Pacing {
        Pacing {
            origin: Origin::Press,
            release_delay_ms: 300,
            chunk_samples: 1_600,
        }
    }

    fn trial(directory: &Path, trial: u64) -> LatencyTrial {
        LatencyTrial {
            trial,
            audio: directory.join(format!("{trial}.wav")),
            padding_samples: 800,
        }
    }

    fn job(directory: &Path) -> LatencyJob {
        LatencyJob::new(
            pipeline(),
            engine(),
            Runner::Pipeline,
            Output::Memory,
            pacing(),
            vec![trial(directory, 7), trial(directory, 3)],
            directory.join("timeline.jsonl"),
        )
        .unwrap()
    }

    #[test]
    fn a_written_latency_job_reads_back_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        let written = job(directory.path());

        write_latency_job(&path, &written).unwrap();

        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["kind"], "latency");
        assert_eq!(value["origin"], "press");
        assert_eq!(value["output"], "memory");
        assert!(
            value.get("runner").is_none(),
            "an older driver reads a pipeline job"
        );
        assert_eq!(read_latency_job(&path).unwrap(), written);
        assert_eq!(
            crate::read_job_kind(&path).unwrap(),
            crate::JobKind::Latency
        );
    }

    fn daemon(home: &Path, output: Output, engine: Engine) -> Result<LatencyJob, JobError> {
        LatencyJob::new(
            pipeline(),
            engine,
            Runner::Daemon {
                home: home.to_owned(),
                own_voice: None,
            },
            output,
            pacing(),
            vec![trial(Path::new("/jobs"), 1)],
            PathBuf::from("/jobs/timeline.jsonl"),
        )
    }

    fn named() -> Engine {
        Engine {
            model: Some(PathBuf::from("/models/parakeet")),
            device: Some(Device::Cpu),
            ..engine()
        }
    }

    #[test]
    fn a_clipboard_job_needs_complete_delivery() {
        let clipboard = |delivery| {
            LatencyJob::new(
                Depth::Pipeline {
                    delivery,
                    application: None,
                },
                engine(),
                Runner::Pipeline,
                Output::Clipboard,
                pacing(),
                vec![trial(Path::new("/jobs"), 1)],
                PathBuf::from("/jobs/timeline.jsonl"),
            )
        };

        assert!(clipboard(Delivery::Complete).is_ok());
        let refused = clipboard(Delivery::Streaming);
        assert!(matches!(refused, Err(JobError::Invalid(_))), "{refused:?}");
    }

    #[test]
    fn a_clipboard_holds_its_last_copy_and_a_field_every_insertion() {
        let attempt = |text: &str, outcome| TimelineAttempt {
            start_ns: 0,
            end_ns: 0,
            text: text.to_owned(),
            layout: None,
            outcome,
        };
        let attempts = [
            attempt("hello", AttemptOutcome::Inserted),
            attempt("lost", AttemptOutcome::Refused("no".to_owned())),
            attempt("first", AttemptOutcome::Copied),
            attempt(" there", AttemptOutcome::Inserted),
            attempt("second", AttemptOutcome::Copied),
        ];

        assert_eq!(Output::Field.final_text(&attempts), "hello there");
        assert_eq!(Output::Memory.final_text(&attempts), "hello there");
        assert_eq!(Output::Clipboard.final_text(&attempts), "second");
        assert_eq!(Output::Clipboard.final_text(&attempts[..2]), "");
    }

    #[test]
    fn a_daemon_job_reads_back_with_its_sandbox() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        let written = daemon(&directory.path().join("home"), Output::Field, named()).unwrap();

        write_latency_job(&path, &written).unwrap();

        assert_eq!(read_latency_job(&path).unwrap(), written);
        assert_eq!(written.runner().kind(), RunnerKind::Daemon);
    }

    #[test]
    fn a_daemon_job_needs_platform_output_a_named_engine_and_an_absolute_sandbox() {
        let home = Path::new("/jobs/home");
        for (home, output, engine) in [
            (home, Output::Memory, named()),
            (
                home,
                Output::Field,
                Engine {
                    model: None,
                    ..named()
                },
            ),
            (
                home,
                Output::Field,
                Engine {
                    device: None,
                    ..named()
                },
            ),
            (Path::new("home"), Output::Field, named()),
        ] {
            let refused = daemon(home, output, engine);

            assert!(matches!(refused, Err(JobError::Invalid(_))), "{refused:?}");
        }
    }

    #[test]
    fn a_latency_job_needs_absolute_paths_unique_trials_and_a_depth_with_latency() {
        let root = Path::new("/jobs");
        let timeline = || root.join("timeline.jsonl");
        for (depth, trials, timeline) in [
            (
                pipeline(),
                vec![trial(Path::new("relative"), 1)],
                timeline(),
            ),
            (
                pipeline(),
                vec![trial(root, 1)],
                PathBuf::from("timeline.jsonl"),
            ),
            (pipeline(), vec![trial(root, 1), trial(root, 1)], timeline()),
            (pipeline(), Vec::new(), timeline()),
            (Depth::Model, vec![trial(root, 1)], timeline()),
        ] {
            let refused = LatencyJob::new(
                depth,
                engine(),
                Runner::Pipeline,
                Output::Memory,
                pacing(),
                trials,
                timeline,
            );

            assert!(matches!(refused, Err(JobError::Invalid(_))), "{refused:?}");
        }
    }

    #[test]
    fn a_latency_job_with_a_field_this_build_lacks_is_unreadable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        let mut value = serde_json::to_value(job(directory.path())).unwrap();
        value["pace"] = "realtime".into();
        std::fs::write(&path, value.to_string()).unwrap();

        assert!(matches!(
            read_latency_job(&path),
            Err(JobError::Unreadable { .. })
        ));
    }

    #[test]
    fn a_chunk_as_long_as_the_replay_stall_is_invalid() {
        let directory = tempfile::tempdir().unwrap();
        let stall = u32::try_from(canonical_samples(REPLAY_STALL)).unwrap();
        let paced = |chunk_samples| {
            LatencyJob::new(
                pipeline(),
                engine(),
                Runner::Pipeline,
                Output::Memory,
                Pacing {
                    chunk_samples,
                    ..pacing()
                },
                vec![trial(directory.path(), 1)],
                directory.path().join("timeline.jsonl"),
            )
        };

        assert!(paced(stall - 1).is_ok());
        let refused = paced(stall);
        assert!(matches!(refused, Err(JobError::Invalid(_))), "{refused:?}");
    }

    #[test]
    fn a_trial_fits_while_its_release_falls_within_the_longest_entry() {
        let pacing = pacing();
        let longest = canonical_samples(LONGEST_ENTRY);
        let delay = 300 * 16;

        assert_eq!(pacing.release(1_000), 1_000 + delay);
        assert!(pacing.fits(800, longest - delay - 800));
        assert!(!pacing.fits(800, longest - delay - 799));
        assert!(!pacing.fits(u64::MAX, 1));
    }

    #[test]
    fn a_latency_job_from_the_schema_before_target_processes_is_unsupported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        let mut value = serde_json::to_value(job(directory.path())).unwrap();
        value["schema"] = 1.into();
        std::fs::write(&path, value.to_string()).unwrap();

        let refused = read_latency_job(&path);

        assert!(
            matches!(refused, Err(JobError::Unsupported { found: 1, .. })),
            "{refused:?}"
        );
    }

    #[test]
    fn an_accuracy_driver_refuses_a_latency_job_without_calling_it_malformed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        write_latency_job(&path, &job(directory.path())).unwrap();

        let refused = read_job(&path);

        assert!(
            matches!(
                refused,
                Err(JobError::Unreadable { .. } | JobError::Unsupported { .. })
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn a_job_of_a_kind_this_build_lacks_is_unreadable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        std::fs::write(&path, r#"{"kind": "telepathy", "schema": 1}"#).unwrap();

        assert!(matches!(
            crate::read_job_kind(&path),
            Err(JobError::Unreadable { .. })
        ));
    }

    fn header() -> TimelineHeader {
        TimelineHeader {
            clock: TimelineClock::UptimeRaw,
            build: Build {
                label: None,
                commit: Some("2c675a00".to_owned()),
                dirty: Some(false),
                version: "0.13.0".to_owned(),
            },
            runner: RunnerKind::Daemon,
            profile: "release".to_owned(),
            model: ModelIdentity {
                path: PathBuf::from("/models/parakeet"),
                files: Vec::new(),
            },
            device: Device::Cpu,
            language: "en".to_owned(),
            writing: Some(Writing::Prose),
            strategy: "agreement".to_owned(),
            stride_ms: Some(160),
            load_ms: 900,
            own_voice: None,
        }
    }

    #[test]
    fn a_header_from_a_driver_before_runners_reads_as_the_pipeline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");
        written(&path, &[recorded(7, &[])]);
        let text = std::fs::read_to_string(&path).unwrap();
        let older = text.replacen(r#""runner":"daemon","#, "", 1);
        assert_ne!(older, text);
        std::fs::write(&path, older).unwrap();

        let timeline = read_timeline_for(&path, [7]).unwrap();

        assert_eq!(timeline.header.runner, RunnerKind::Pipeline);
    }

    fn recorded(trial: u64, edits: &[(u64, &str)]) -> TimelineTrial {
        let mut units = 0;
        let edits: Vec<OutputEdit> = edits
            .iter()
            .map(|&(at_ns, inserted)| {
                let start = units;
                units += inserted.encode_utf16().count();
                OutputEdit {
                    at_ns,
                    replaced: start..start,
                    inserted: inserted.to_owned(),
                }
            })
            .collect();
        TimelineTrial {
            trial,
            origin_ns: 1_000,
            padding_samples: 800,
            ready_ns: Some(2_000),
            release_ns: None,
            ended_ns: 9_000,
            late_ns: 40,
            chunks: 12,
            chunk_sends: Vec::new(),
            outcome: TrialOutcome::Heard,
            attempts: Vec::new(),
            edits,
            marks: Vec::new(),
            marks_dropped: 0,
        }
    }

    fn written(path: &Path, trials: &[TimelineTrial]) {
        let mut writer = TimelineFile::create(path)
            .unwrap()
            .start(&header())
            .unwrap();
        for trial in trials {
            writer.push(trial).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn a_finished_timeline_reads_back_in_trial_order() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");
        let mut fielded = recorded(3, &[]);
        let layout = Some(vec![PlacedPiece {
            piece: 0,
            bytes: 0..2,
        }]);
        fielded.attempts = vec![
            TimelineAttempt {
                start_ns: 6_000,
                end_ns: 6_100,
                text: "go".to_owned(),
                layout: layout.clone(),
                outcome: AttemptOutcome::Refused("the target changed".to_owned()),
            },
            TimelineAttempt {
                start_ns: 6_200,
                end_ns: 6_300,
                text: "go".to_owned(),
                layout,
                outcome: AttemptOutcome::Inserted,
            },
            TimelineAttempt {
                start_ns: 6_400,
                end_ns: 6_500,
                text: " ".to_owned(),
                layout: None,
                outcome: AttemptOutcome::Inserted,
            },
        ];
        fielded.chunk_sends = vec![
            ChunkSend {
                end: 1_600,
                sent_ns: 2_000,
            },
            ChunkSend {
                end: 3_200,
                sent_ns: 2_100,
            },
        ];
        fielded.marks = vec![
            TimelineMark {
                at_ns: 5_700,
                kind: MarkKind::Claimed,
            },
            TimelineMark {
                at_ns: 5_800,
                kind: MarkKind::Released { words: vec![0] },
            },
            TimelineMark {
                at_ns: 5_900,
                kind: MarkKind::Sink {
                    piece: 0,
                    words: vec![0],
                    per_word: true,
                },
            },
        ];
        fielded.marks_dropped = 3;
        let mut rejected = recorded(9, &[]);
        rejected.outcome = TrialOutcome::Rejected("the audio is not 16 kHz mono".to_owned());
        let trials = [
            recorded(7, &[(5_000, "héllo"), (5_000, " world")]),
            fielded,
            rejected,
        ];

        written(&path, &trials);

        let first = std::fs::read_to_string(&path).unwrap();
        let first = first.lines().next().unwrap();
        let stamp = format!(r#"{{"schema":{TIMELINE_SCHEMA},"clock":"CLOCK_UPTIME_RAW","#);
        assert!(first.starts_with(&stamp), "{first}");
        let timeline = read_timeline_for(&path, [7, 3, 9]).unwrap();
        assert_eq!(timeline.header, header());
        assert_eq!(timeline.trials, trials);
        assert_eq!(timeline.trials[0].edits[1].replaced, 5..5);
    }

    #[test]
    fn a_timeline_from_the_schema_before_its_build_profile_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");
        written(&path, &[recorded(7, &[(5_000, "hello")])]);
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replacen(
                &format!(r#""schema":{TIMELINE_SCHEMA}"#),
                r#""schema":5"#,
                1,
            )
            .replacen(r#""profile":"release","#, "", 1)
            .replacen(r#""strategy":"agreement","#, "", 1);
        std::fs::write(&path, text).unwrap();

        let refused = read_timeline_for(&path, [7]);

        assert!(
            matches!(refused, Err(TimelineError::Unsupported { found: 5 })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_timeline_refuses_marks_that_go_back_in_time() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");
        let mut trial = recorded(7, &[]);
        trial.marks = [20, 10]
            .map(|at_ns| TimelineMark {
                at_ns,
                kind: MarkKind::Available { end: 1_600 },
            })
            .to_vec();

        written(&path, &[trial]);

        assert!(matches!(
            read_timeline_for(&path, [7]),
            Err(TimelineError::Disordered { line: 2, .. })
        ));
    }

    #[test]
    fn a_stopped_drivers_timeline_keeps_its_whole_lines() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");
        let mut writer = TimelineFile::create(&path)
            .unwrap()
            .start(&header())
            .unwrap();
        writer.push(&recorded(7, &[(5_000, "hello")])).unwrap();
        drop(writer);
        let part = part_path(&path);
        let mut bytes = std::fs::read(&part).unwrap();
        bytes.extend_from_slice(br#"{"trial":3,"origin"#);
        std::fs::write(&part, bytes).unwrap();

        let partial = read_partial_timeline_for(&path, [7, 3, 9])
            .unwrap()
            .unwrap();

        assert_eq!(partial.trials, [recorded(7, &[(5_000, "hello")])]);
        assert!(read_timeline_for(&part, [7, 3, 9]).is_err());
        assert!(
            read_partial_timeline_for(&directory.path().join("never"), [7])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_timeline_refuses_edits_that_go_back_in_time() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");

        written(
            &path,
            &[recorded(7, &[(5_000, "hello"), (4_999, " world")])],
        );

        assert!(matches!(
            read_timeline_for(&path, [7]),
            Err(TimelineError::Disordered { line: 2, .. })
        ));
    }

    #[test]
    fn a_timeline_must_answer_each_trial_in_job_order() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");

        written(&path, &[recorded(3, &[]), recorded(7, &[])]);

        for trials in [&[7, 3][..], &[3], &[3, 7, 9]] {
            assert!(
                matches!(
                    read_timeline_for(&path, trials.iter().copied()),
                    Err(TimelineError::Mismatch { .. })
                ),
                "{trials:?}"
            );
        }
    }

    #[test]
    fn a_reversed_edit_range_is_malformed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.jsonl");
        written(&path, &[recorded(7, &[(5_000, "hello")])]);
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("[0,0]", "[3,1]");
        std::fs::write(&path, text).unwrap();

        assert!(matches!(
            read_timeline_for(&path, [7]),
            Err(TimelineError::Malformed { line: 2, .. })
        ));
    }
}
