//! One latency block: a driver process running one job. A memory block only
//! reports progress; a field block trades barrier lines on the driver's
//! stdout and stdin, with the field reset and sealed between. Only framed
//! lines on stdout reach the barrier; the rest are progress.

use std::fmt;
#[cfg(test)]
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{ChildStdin, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use aria_bench_driver::{BARRIER_VERSION, BarrierLine, DriverExit, PostedDigest};
use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::process::{ChildProcess, RunError};

use super::target::{Field, SealError, Sealed, TargetError};
use crate::speech::driver::{Driver, DriverError, Ending, Exit, STDERR_TAIL};

/// Longer than any barrier line: the frame, `posted`, a trial, a hash and a
/// length.
const MAX_LINE: u64 = 256;
/// How long a driver that closed its stdout has to exit.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// How often a wait for the driver checks for cancellation.
const POLL: Duration = Duration::from_millis(50);

/// How one latency block's driver process ended. What each ending means for
/// the block's trials is `compare::judge`'s to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockEnd {
    Complete,
    /// The driver reported a failure of its own.
    Failed(ExitStatus),
    /// It crashed or stalled.
    Crashed(Ending),
    /// It refused the job as a usage error.
    Refused(ExitStatus),
    /// The field stayed healthy, but never received what the driver posted
    /// for `trial`.
    Unreceived {
        trial: u64,
    },
    /// The field lost focus or failed during `trial`.
    Untrusted {
        trial: u64,
        reason: String,
    },
    /// The driver broke the barrier.
    Broken {
        reason: String,
    },
}

impl fmt::Display for BlockEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete => f.write_str("complete"),
            Self::Failed(status) | Self::Refused(status) => write!(f, "driver {status}"),
            Self::Crashed(ending) => write!(f, "{ending}"),
            Self::Unreceived { trial } => {
                write!(f, "the field never received what trial {trial} posted")
            }
            Self::Untrusted { trial, reason } => write!(f, "trial {trial}: {reason}"),
            Self::Broken { reason } => f.write_str(reason),
        }
    }
}

#[derive(Debug)]
pub(super) struct Timed {
    pub(super) end: BlockEnd,
    pub(super) stderr_tail: String,
}

/// Runs one memory job in one process, with no restart: a restarted driver
/// would start its trials cold. Each trial gets a window from the audio it
/// replays, as an entry does.
pub(super) fn time(
    driver: &Driver,
    job_file: &Path,
    trials: &[(u64, Duration)],
    mut progress: impl FnMut(u64) + Send,
    cancel: &CancelToken,
) -> Result<Timed, DriverError> {
    let names: Vec<String> = trials.iter().map(|(trial, _)| trial.to_string()).collect();
    let ids: Vec<&str> = names.iter().map(String::as_str).collect();
    let replays: Vec<Duration> = trials.iter().map(|(_, replay)| *replay).collect();
    // The driver reports trials in job order, so the n-th report is the
    // n-th trial.
    let mut reported = trials.iter().map(|(trial, _)| *trial);
    let mut heard = |_: &str| {
        if let Some(trial) = reported.next() {
            progress(trial);
        }
    };
    let ended = driver.attempt(job_file, &ids, &replays, &mut heard, cancel)?;
    match Stop::from(ended.exit) {
        Stop::Unsupported => Err(DriverError::Unsupported {
            stderr_tail: ended.stderr,
        }),
        Stop::End(end) => Ok(Timed {
            end,
            stderr_tail: ended.stderr,
        }),
    }
}

/// What a field block's driver and field did.
#[derive(Debug)]
pub(super) struct Fielded {
    pub(super) end: BlockEnd,
    pub(super) stderr_tail: String,
    /// Each trial the field sealed, warm-up included, in order.
    pub(super) sealed: Vec<(u64, Sealed)>,
}

/// The field a block types into. It opens only once the block's driver
/// named its barrier and is ready for its first trial, so a driver that
/// refuses the job never opens one.
pub(super) struct Opening<'o, F> {
    field: Option<Result<F, TargetError>>,
    open: &'o mut dyn FnMut() -> Result<F, TargetError>,
}

impl<'o, F> Opening<'o, F> {
    /// `field` when an earlier block left one open, else one `open` makes.
    pub(super) fn new(
        field: Option<F>,
        open: &'o mut dyn FnMut() -> Result<F, TargetError>,
    ) -> Self {
        Self {
            field: field.map(Ok),
            open,
        }
    }

    fn opened(&mut self) -> Result<&mut F, &TargetError> {
        self.field
            .get_or_insert_with(|| (self.open)())
            .as_mut()
            .map_err(|error| &*error)
    }

    /// The field once it opened, `None` when no trial needed it, or why it
    /// could not open.
    pub(super) fn into_field(self) -> Result<Option<F>, TargetError> {
        self.field.transpose()
    }
}

/// The line the barrier waits for next.
#[derive(Debug, Clone, Copy)]
enum Due {
    Version,
    Ready(usize),
    Posted(usize),
    Progress(usize),
    Exit,
}

enum Stop {
    End(BlockEnd),
    Unsupported,
}

impl From<Exit> for Stop {
    fn from(exit: Exit) -> Self {
        match exit {
            Exit::Coded(DriverExit::Complete, _) => Self::End(BlockEnd::Complete),
            Exit::Coded(DriverExit::Failed, status) => Self::End(BlockEnd::Failed(status)),
            Exit::Coded(DriverExit::Usage, status) => Self::End(BlockEnd::Refused(status)),
            Exit::Coded(DriverExit::Unsupported, _) => Self::Unsupported,
            Exit::Stopped(ending) => Self::End(BlockEnd::Crashed(ending)),
        }
    }
}

/// Runs one field job in one process. Before each trial the field is reset;
/// after it, the field must hold what the driver posted within `receipt`. A
/// field that never received it, lost focus or failed, or a driver that broke
/// the barrier, stops the block.
pub(super) fn time_field<F: Field>(
    driver: &Driver,
    job_file: &Path,
    trials: &[(u64, Duration)],
    field: &mut Opening<'_, F>,
    receipt: Duration,
    mut progress: impl FnMut(u64),
    cancel: &CancelToken,
) -> Result<Fielded, DriverError> {
    if cancel.is_cancelled() {
        return Err(DriverError::Cancelled);
    }
    let run = |source| DriverError::Run {
        path: driver.path().to_owned(),
        source,
    };
    let mut command = driver.command(job_file)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child =
        ChildProcess::spawn(&mut command).map_err(|error| run(RunError::Spawn(error)))?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.take_stdin(), child.take_stdout(), child.take_stderr())
    else {
        return Err(run(RunError::Read(io::Error::other(
            "the driver's pipes were not set up",
        ))));
    };
    let (stopped, sealed, stderr_tail) = thread::scope(|scope| {
        let mut running = Running { stdin, child };
        let tail = scope.spawn(move || read_tail(stderr, STDERR_TAIL));
        let (sender, lines) = mpsc::channel();
        scope.spawn(move || forward_lines(stdout, &sender));
        let mut barrier = Barrier {
            driver,
            trials,
            field,
            receipt,
            stdin: &mut running.stdin,
            sealed: Vec::new(),
        };
        let stopped = barrier.run(&mut running.child, &lines, &mut progress, cancel);
        if let Err(error) = running.child.terminate_in_place() {
            tracing::warn!(%error, "the field block's driver did not stop cleanly");
        }
        let stderr_tail = tail
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (stopped, barrier.sealed, stderr_tail)
    });
    let stopped = stopped?;
    let stderr_tail = stderr_tail.map_err(|error| run(RunError::Read(error)))?;
    let stderr_tail = String::from_utf8_lossy(&stderr_tail).into_owned();
    match stopped {
        Stop::Unsupported => Err(DriverError::Unsupported { stderr_tail }),
        Stop::End(end) => Ok(Fielded {
            end,
            stderr_tail,
            sealed,
        }),
    }
}

/// A field block's driver. Dropping it, as a panic unwinding the block's
/// scope does, ends the driver, so the threads reading its pipes end and the
/// scope can join them.
struct Running {
    /// Declared first so it drops first: the driver sees the barrier close
    /// before it is terminated.
    stdin: ChildStdin,
    child: ChildProcess,
}

struct Barrier<'b, 'o, F> {
    driver: &'b Driver,
    trials: &'b [(u64, Duration)],
    field: &'b mut Opening<'o, F>,
    receipt: Duration,
    stdin: &'b mut ChildStdin,
    sealed: Vec<(u64, Sealed)>,
}

impl<F: Field> Barrier<'_, '_, F> {
    fn run(
        &mut self,
        child: &mut ChildProcess,
        lines: &Receiver<Vec<u8>>,
        progress: &mut impl FnMut(u64),
        cancel: &CancelToken,
    ) -> Result<Stop, DriverError> {
        let replays: Vec<Duration> = self.trials.iter().map(|(_, replay)| *replay).collect();
        let mut due = Due::Version;
        let mut window = self.driver.window(&replays, 0);
        let mut deadline = Instant::now() + window;
        loop {
            if cancel.is_cancelled() {
                return Err(DriverError::Cancelled);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let line = match lines.recv_timeout(left.min(POLL)) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) if left.is_zero() => {
                    return Ok(Stop::End(BlockEnd::Crashed(Ending::Stalled(window))));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return self.exited(child, due, cancel),
            };
            due = match self.answer(due, &line, progress, cancel) {
                Ok(Some(next)) => next,
                Ok(None) => continue,
                Err(_) if cancel.is_cancelled() => return Err(DriverError::Cancelled),
                Err(end) => return Ok(Stop::End(end)),
            };
            let completed = match due {
                Due::Version => 0,
                Due::Ready(index) | Due::Posted(index) | Due::Progress(index) => index,
                Due::Exit => replays.len(),
            };
            window = self.driver.window(&replays, completed);
            deadline = Instant::now() + window;
        }
    }

    /// Acts on one line from the driver, and says what is due next: `None`
    /// when the line is progress that moves nothing on. Until the driver
    /// names its barrier version, no line is progress.
    fn answer(
        &mut self,
        due: Due,
        line: &[u8],
        progress: &mut impl FnMut(u64),
        cancel: &CancelToken,
    ) -> Result<Option<Due>, BlockEnd> {
        let line = std::str::from_utf8(line).unwrap_or_default();
        let framed = BarrierLine::is_framed(line);
        let next = match due {
            Due::Version => {
                let spoken = BarrierLine::Version {
                    version: BARRIER_VERSION,
                };
                match line.parse() {
                    Ok(version) if version == spoken => {}
                    Ok(BarrierLine::Version { version }) => {
                        return Err(BlockEnd::Broken {
                            reason: format!(
                                "the driver speaks barrier version {version}, not {BARRIER_VERSION}"
                            ),
                        });
                    }
                    _ => return Err(broken(&spoken.to_string())),
                }
                if self.trials.is_empty() {
                    Due::Exit
                } else {
                    Due::Ready(0)
                }
            }
            Due::Ready(_) | Due::Posted(_) | Due::Exit if !framed => return Ok(None),
            Due::Ready(index) => {
                let trial = self.trials[index].0;
                let ready = BarrierLine::Ready { trial };
                if line.parse() != Ok(ready) {
                    return Err(broken(&ready.to_string()));
                }
                let untrusted = |error: &TargetError| BlockEnd::Untrusted {
                    trial,
                    reason: aria_kit::primitives::error_chain(error),
                };
                let field = self.field.opened().map_err(untrusted)?;
                field.reset().map_err(|error| untrusted(&error))?;
                let pid = field.pid();
                self.send(BarrierLine::Go { trial, pid })?;
                Due::Posted(index)
            }
            Due::Posted(index) => {
                let trial = self.trials[index].0;
                let digest = match line.parse() {
                    Ok(BarrierLine::Posted {
                        trial: posted,
                        digest,
                    }) if posted == trial => digest,
                    _ => return Err(broken(&format!("barrier posted {trial} DIGEST"))),
                };
                let received = |text: &str| PostedDigest::from_text(text) == digest;
                let deadline = Instant::now().checked_add(self.receipt).ok_or_else(|| {
                    BlockEnd::Untrusted {
                        trial,
                        reason: "the receipt wait is past any clock reading".to_owned(),
                    }
                })?;
                let field = self.field.opened().map_err(|error| BlockEnd::Untrusted {
                    trial,
                    reason: aria_kit::primitives::error_chain(error),
                })?;
                match field.seal(deadline, cancel, received) {
                    Ok(sealed) => self.sealed.push((trial, sealed)),
                    Err(SealError::Unreceived) => return Err(BlockEnd::Unreceived { trial }),
                    Err(error @ (SealError::FocusLost | SealError::Target(_))) => {
                        return Err(BlockEnd::Untrusted {
                            trial,
                            reason: aria_kit::primitives::error_chain(&error),
                        });
                    }
                }
                self.send(BarrierLine::Sealed { trial })?;
                Due::Progress(index)
            }
            Due::Progress(index) => {
                let trial = self.trials[index].0;
                let expected = trial.to_string();
                if framed {
                    return Err(broken(&expected));
                }
                if line != expected {
                    return Ok(None);
                }
                progress(trial);
                if index + 1 == self.trials.len() {
                    Due::Exit
                } else {
                    Due::Ready(index + 1)
                }
            }
            Due::Exit => return Err(broken("the driver's exit")),
        };
        Ok(Some(next))
    }

    fn send(&mut self, line: BarrierLine) -> Result<(), BlockEnd> {
        writeln!(self.stdin, "{line}")
            .and_then(|()| self.stdin.flush())
            .map_err(|error| BlockEnd::Broken {
                reason: format!("the driver stopped reading the barrier: {error}"),
            })
    }

    /// The driver closed its stdout: only a clean exit after its last trial
    /// completes the block.
    fn exited(
        &self,
        child: &mut ChildProcess,
        due: Due,
        cancel: &CancelToken,
    ) -> Result<Stop, DriverError> {
        let waited = child
            .wait_until(Instant::now() + EXIT_GRACE, || cancel.is_cancelled())
            .map_err(|source| DriverError::Run {
                path: self.driver.path().to_owned(),
                source: RunError::Wait(source),
            })?;
        Ok(match Exit::from_wait(waited, EXIT_GRACE, cancel)? {
            Exit::Coded(DriverExit::Complete, _) if !matches!(due, Due::Exit) => {
                Stop::End(broken("the next barrier line"))
            }
            exit => Stop::from(exit),
        })
    }
}

/// Names what was due, never what the driver sent instead.
fn broken(expected: &str) -> BlockEnd {
    BlockEnd::Broken {
        reason: format!("the driver broke the barrier while `{expected}` was due"),
    }
}

/// Every line, without its newline, until the pipe closes. An overlong
/// line arrives cut and the rest of it never arrives, so it matches nothing.
fn forward_lines(pipe: impl Read, sender: &mpsc::Sender<Vec<u8>>) {
    let mut reader = BufReader::new(pipe);
    loop {
        let mut line = Vec::new();
        match reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        } else if reader.skip_until(b'\n').is_err() {
            return;
        }
        if sender.send(line).is_err() {
            return;
        }
    }
}

/// The last `limit` bytes of `pipe`, read until it closes.
fn read_tail(mut pipe: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut chunk = [0; 8 * 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                kept.extend_from_slice(&chunk[..read]);
                // Trimming only past twice the limit keeps the copying linear.
                if kept.len() > limit.saturating_mul(2) {
                    kept.drain(..kept.len() - limit);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    kept.drain(..kept.len().saturating_sub(limit));
    Ok(kept)
}

/// A latency driver that answers every trial in its job the same way: from
/// an origin at one second, capture is ready 50 ms later and `words of ID`
/// lands at three seconds. `behavior` changes
/// that: `slow` lands 100 ms later, `early` lands 1.9 s sooner, before most
/// words end, `fails-at-0` and `fails-at-1` exit as failed on the warm-up
/// or trial 1, `warm-up-fails` records its warm-up as failed and goes on,
/// `crashes-at-1` panics on trial 1, `refuses-at-1` exits as unsupported on
/// trial 1, `late-at-1` reports trial 1 sent 50 ms late, `unready-at-1`
/// reports that capture never got ready for trial 1, `padded-at-1` reports
/// other leading silence for trial 1, `rejected-at-1` reports that it
/// refused trial 1's audio, `owner-only-at-1` marks trial 1's press as
/// letting out only the owner's words, and `in-two` finalizes the words at
/// 2.5 s, then types `words` at 2.8 s and ` of ID` at three seconds.
#[cfg(test)]
pub(super) fn fake_latency(folder: &Path, behavior: &str) -> Driver {
    const SCRIPT: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
job="$1"
grep -q '^  "kind": "latency",$' "$job" || { echo "not a latency job" >&2; exit 3; }
timeline=$(sed -n 's/^  "timeline": "\(.*\)"$/\1/p' "$job")
part="$timeline.part"
printf '{"schema":TIMELINE_SCHEMA,"clock":"CLOCK_UPTIME_RAW","build":{"label":"fake","commit":"0000000","dirty":false,"version":"0.0.0"},"profile":"release","model":{"path":"/models/fake","files":[]},"device":"cpu","language":"en","writing":"commands","strategy":"agreement","stride_ms":80,"load_ms":5}\n' > "$part"
edit() { printf '{"at_ns":%s,"replaced":[%s,%s],"inserted":"%s"}' "$1" "$2" "$2" "$3"; }
attempt() { printf '{"start_ns":%s,"end_ns":%s,"text":"%s","layout":null,"outcome":"inserted"}' "$1" "$1" "$2"; }
awk -F'"' '
  /^      "trial": / { trial = $3; gsub(/[^0-9]/, "", trial) }
  /^      "audio": / { audio = $4 }
  /^      "padding_samples": / { padding = $3; gsub(/[^0-9]/, "", padding); print trial, audio, padding }
' "$job" | while read -r trial audio padding; do
  id=$(basename "$audio" .wav)
  at=3000000000
  late=0
  ready=1050000000
  outcome='"heard"'
  first=
  marks='[]'
  case "BEHAVIOR:$trial" in
    fails-at-0:0) echo "failed at the warm-up" >&2; exit 1 ;;
    fails-at-1:1) echo "failed at trial 1" >&2; exit 1 ;;
    crashes-at-1:1) echo "panicked at trial 1" >&2; exit 101 ;;
    refuses-at-1:1) echo "refused trial 1" >&2; exit 3 ;;
    late-at-1:1) late=50000000 ;;
    unready-at-1:1) ready=null ;;
    padded-at-1:1) padding=$((padding + 1)) ;;
    rejected-at-1:1) outcome='{"rejected":"the audio is too long"}' ;;
    owner-only-at-1:1) marks='[{"at_ns":1100000000,"kind":{"admitting":{"admission":"owner_only"}}}]' ;;
    warm-up-fails:0) outcome='{"failed":"the press did not start"}' ;;
    slow:*) at=3100000000 ;;
    early:*) at=1100000000 ;;
    in-two:*)
      first=2800000000
      marks='[{"at_ns":2500000000,"kind":{"finalized":{"segment":0,"words":[0,1,2]}}}]'
      ;;
  esac
  if [ -n "$first" ]; then
    edits="$(edit "$first" 0 words),$(edit "$at" 5 " of $id")"
    attempts="$(attempt "$first" words),$(attempt "$at" " of $id")"
  else
    edits=$(edit "$at" 0 "words of $id")
    attempts=$(attempt "$at" "words of $id")
  fi
  printf '{"trial":%s,"origin_ns":1000000000,"padding_samples":%s,"ready_ns":%s,"release_ns":2000000000,"ended_ns":3200000000,"late_ns":%s,"chunks":5,"chunk_sends":[],"outcome":%s,"edits":[%s],"attempts":[%s],"marks":%s,"marks_dropped":0}\n' \
    "$trial" "$padding" "$ready" "$late" "$outcome" "$edits" "$attempts" "$marks" >> "$part"
  echo "$trial"
done || exit $?
ln "$part" "$timeline" && rm "$part"
"#;
    fs::create_dir_all(folder).unwrap();
    let path = folder.join("aria-bench-driver");
    let script = SCRIPT
        .replace(
            "TIMELINE_SCHEMA",
            &aria_bench_driver::TIMELINE_SCHEMA.to_string(),
        )
        .replace("BEHAVIOR", behavior);
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    Driver::open(&path, folder).unwrap()
}

/// The target process a fake field driver must be told to type into.
#[cfg(test)]
pub(super) const FAKE_FIELD_PID: u32 = 4242;

/// A field driver that speaks the barrier, as the real one does, and posts
/// `words of ID` for each trial with its insertion call at nine seconds.
/// `wrong-posted` reports trial 1's post as trial 2's, `other-barrier`
/// speaks the next barrier version, `mimics-barrier` writes each of its
/// barrier lines once unframed, as progress, before it, `on-gpu` reports
/// another device, `debug-build` another build profile, `daemon-runner`
/// another runner, and `writes-pid` writes its process ID to `JOB.pid`. A
/// daemon job's driver checks that `HOME` is its sandbox, and writes a
/// settings file there.
#[cfg(test)]
pub(super) fn fake_field(folder: &Path, behavior: &str) -> Driver {
    const SCRIPT: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
job="$1"
grep -q '^  "output": "field",$' "$job" || { echo "not a field job" >&2; exit 3; }
digest() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi; }
timeline=$(sed -n 's/^  "timeline": "\(.*\)"$/\1/p' "$job")
part="$timeline.part"
trials=$(mktemp)
awk -F'"' '
  /^      "trial": / { trial = $3; gsub(/[^0-9]/, "", trial) }
  /^      "audio": / { audio = $4 }
  /^      "padding_samples": / { padding = $3; gsub(/[^0-9]/, "", padding); print trial, audio, padding }
' "$job" > "$trials"
device=cpu
[ BEHAVIOR = on-gpu ] && device=gpu
profile=release
[ BEHAVIOR = debug-build ] && profile=debug
[ BEHAVIOR = writes-pid ] && echo $$ > "$job.pid"
runner=pipeline
home=$(sed -n 's/^      "home": "\(.*\)"$/\1/p' "$job")
if [ -n "$home" ]; then
  [ "$HOME" = "$home" ] || { echo "HOME is not the sandbox" >&2; exit 1; }
  echo "[stt]" > "$home/settings.toml"
  runner=daemon
fi
[ BEHAVIOR = daemon-runner ] && runner=daemon
printf '{"schema":TIMELINE_SCHEMA,"clock":"CLOCK_UPTIME_RAW","build":{"label":"fake","commit":"0000000","dirty":false,"version":"0.0.0"},"runner":"%s","profile":"%s","model":{"path":"/models/fake","files":[]},"device":"%s","language":"en","writing":"commands","strategy":"agreement","stride_ms":80,"load_ms":5}\n' "$runner" "$profile" "$device" > "$part"
version=BARRIER_VERSION
[ BEHAVIOR = other-barrier ] && version=$((version + 1))
echo "barrier version $version"
say() {
  [ BEHAVIOR = mimics-barrier ] && echo "$1"
  echo "barrier $1"
}
while read -r trial audio padding <&3; do
  say "ready $trial"
  read -r line || exit 1
  [ "$line" = "barrier go $trial PID" ] || { echo "expected go $trial PID" >&2; exit 1; }
  text="words of $(basename "$audio" .wav)"
  printf '{"trial":%s,"origin_ns":1000000000,"padding_samples":%s,"ready_ns":1000000000,"release_ns":2000000000,"ended_ns":9200000000,"late_ns":0,"chunks":5,"chunk_sends":[],"outcome":"heard","edits":[],"attempts":[{"start_ns":9000000000,"end_ns":9000000100,"text":"%s","layout":null,"outcome":"inserted"}],"marks":[],"marks_dropped":0}\n' \
    "$trial" "$padding" "$text" >> "$part"
  hash=$(printf '%s' "$text" | digest | cut -d' ' -f1)
  posted=$trial
  [ "BEHAVIOR:$trial" = "wrong-posted:1" ] && posted=2
  say "posted $posted $hash ${#text}"
  read -r line || exit 1
  [ "$line" = "barrier sealed $trial" ] || { echo "expected sealed $trial" >&2; exit 1; }
  echo "$trial"
done 3< "$trials"
rm "$trials"
ln "$part" "$timeline" && rm "$part"
"#;
    fs::create_dir_all(folder).unwrap();
    let path = folder.join("aria-bench-driver");
    let script = SCRIPT
        .replace(
            "TIMELINE_SCHEMA",
            &aria_bench_driver::TIMELINE_SCHEMA.to_string(),
        )
        .replace("BARRIER_VERSION", &BARRIER_VERSION.to_string())
        .replace("BEHAVIOR", behavior)
        .replace("PID", &FAKE_FIELD_PID.to_string());
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    Driver::open(&path, folder).unwrap()
}

#[cfg(test)]
mod tests {
    use std::panic::{self, AssertUnwindSafe};
    use std::process::Command;

    use aria_kit::primitives::process::{Bounds, Capture, run};

    use super::*;

    /// A field that holds whatever the driver posts.
    struct Receiving;

    impl Field for Receiving {
        fn pid(&self) -> u32 {
            FAKE_FIELD_PID
        }

        fn reset(&mut self) -> Result<(), TargetError> {
            Ok(())
        }

        fn seal(
            &mut self,
            _deadline: Instant,
            _cancel: &CancelToken,
            _received: impl Fn(&str) -> bool,
        ) -> Result<Sealed, SealError> {
            Ok(Sealed {
                edits: Vec::new(),
                final_text: String::new(),
            })
        }

        fn finish(self) -> Result<(), TargetError> {
            Ok(())
        }
    }

    fn write_field_job(path: &Path, timeline: &Path, trials: &[u64]) {
        let trials: Vec<String> = trials
            .iter()
            .map(|trial| {
                format!(
                    "    {{\n      \"trial\": {trial},\n      \"audio\": \"/corpus/{trial}.wav\",\n      \"padding_samples\": 0\n    }}"
                )
            })
            .collect();
        let job = format!(
            "{{\n  \"output\": \"field\",\n  \"trials\": [\n{}\n  ],\n  \"timeline\": \"{}\"\n}}\n",
            trials.join(",\n"),
            timeline.display()
        );
        fs::write(path, job).unwrap();
    }

    fn is_running(pid: u32) -> bool {
        let bounds = Bounds {
            timeout: Duration::from_secs(5),
            stdout: Capture::KeepTail(0),
            stderr: Capture::KeepTail(0),
        };
        let mut kill = Command::new("kill");
        kill.args(["-0", &pid.to_string()]);
        run(&mut kill, &[], bounds, &CancelToken::never())
            .expect("kill runs")
            .status
            .success()
    }

    #[test]
    fn a_panic_mid_block_ends_the_driver_and_returns() {
        let folder = tempfile::tempdir().unwrap();
        let driver = fake_field(&folder.path().join("driver"), "writes-pid");
        let job_file = folder.path().join("job.json");
        write_field_job(&job_file, &folder.path().join("timeline.jsonl"), &[0, 1]);
        let pid_file = folder.path().join("job.json.pid");
        let (sender, returned) = mpsc::channel();

        thread::spawn(move || {
            let mut open = || Ok(Receiving);
            let timed = panic::catch_unwind(AssertUnwindSafe(|| {
                time_field(
                    &driver,
                    &job_file,
                    &[(0, Duration::ZERO), (1, Duration::ZERO)],
                    &mut Opening::new(None, &mut open),
                    Duration::from_secs(1),
                    |_| panic!("the progress observer panics"),
                    &CancelToken::never(),
                )
            }));
            sender.send(timed.is_err()).unwrap();
        });
        let panicked = returned
            .recv_timeout(Duration::from_secs(30))
            .expect("the block returns once its progress panics");

        assert!(panicked);
        let pid = fs::read_to_string(pid_file).unwrap();
        assert!(!is_running(pid.trim().parse().unwrap()));
    }

    /// Times `trials` through a fake field driver doing `behavior`, into a
    /// field opened only when a trial needs it. Returns what the block did,
    /// the trials it heard, and how many fields it opened.
    fn time_fake_field(behavior: &str, trials: &[u64]) -> (Fielded, Vec<u64>, usize) {
        let folder = tempfile::tempdir().unwrap();
        let driver = fake_field(&folder.path().join("driver"), behavior);
        let job_file = folder.path().join("job.json");
        write_field_job(&job_file, &folder.path().join("timeline.jsonl"), trials);
        let trials: Vec<(u64, Duration)> = trials
            .iter()
            .map(|&trial| (trial, Duration::ZERO))
            .collect();
        let mut heard = Vec::new();
        let mut opened = 0;
        let mut open = || {
            opened += 1;
            Ok(Receiving)
        };
        let fielded = time_field(
            &driver,
            &job_file,
            &trials,
            &mut Opening::new(None, &mut open),
            Duration::from_secs(1),
            |trial| heard.push(trial),
            &CancelToken::never(),
        )
        .unwrap();
        (fielded, heard, opened)
    }

    #[test]
    fn a_driver_that_refuses_the_job_never_opens_the_field() {
        let folder = tempfile::tempdir().unwrap();
        let driver = fake_field(&folder.path().join("driver"), "");
        let job_file = folder.path().join("job.json");
        fs::write(&job_file, "{\n  \"output\": \"memory\"\n}\n").unwrap();
        let mut opened = 0;
        let mut open = || {
            opened += 1;
            Ok(Receiving)
        };

        let timed = time_field(
            &driver,
            &job_file,
            &[(0, Duration::ZERO)],
            &mut Opening::new(None, &mut open),
            Duration::from_secs(1),
            |_| {},
            &CancelToken::never(),
        );

        assert!(
            matches!(timed, Err(DriverError::Unsupported { .. })),
            "{timed:?}"
        );
        assert_eq!(opened, 0);
    }

    #[test]
    fn a_field_that_cannot_open_ends_the_block_before_any_go() {
        let folder = tempfile::tempdir().unwrap();
        let driver = fake_field(&folder.path().join("driver"), "");
        let job_file = folder.path().join("job.json");
        write_field_job(&job_file, &folder.path().join("timeline.jsonl"), &[0]);
        let mut open = || Err::<Receiving, _>(TargetError::Focus);
        let mut field = Opening::new(None, &mut open);

        let fielded = time_field(
            &driver,
            &job_file,
            &[(0, Duration::ZERO)],
            &mut field,
            Duration::from_secs(1),
            |_| {},
            &CancelToken::never(),
        )
        .unwrap();

        assert!(
            matches!(fielded.end, BlockEnd::Untrusted { trial: 0, .. }),
            "{fielded:?}"
        );
        assert!(matches!(field.into_field(), Err(TargetError::Focus)));
    }

    #[test]
    fn a_progress_line_that_mimics_a_barrier_line_neither_breaks_nor_passes_it() {
        let (fielded, heard, opened) = time_fake_field("mimics-barrier", &[0, 1]);

        assert_eq!(fielded.end, BlockEnd::Complete);
        let sealed: Vec<u64> = fielded.sealed.iter().map(|(trial, _)| *trial).collect();
        assert_eq!(sealed, [0, 1]);
        assert_eq!(heard, [0, 1]);
        assert_eq!(opened, 1, "one field serves every trial");
    }

    #[test]
    fn a_driver_of_another_barrier_version_breaks_the_barrier() {
        let (fielded, heard, opened) = time_fake_field("other-barrier", &[0]);

        let reason = format!(
            "the driver speaks barrier version {}, not {BARRIER_VERSION}",
            BARRIER_VERSION + 1
        );
        assert_eq!(fielded.end, BlockEnd::Broken { reason });
        assert!(fielded.sealed.is_empty());
        assert!(heard.is_empty());
        assert_eq!(opened, 0);
    }

    #[test]
    fn the_rest_of_an_overlong_line_never_arrives_as_a_line() {
        let overlong = "x".repeat(MAX_LINE as usize);
        let stdout = format!("{overlong}barrier ready 0\n0\n");
        let (sender, lines) = mpsc::channel();

        forward_lines(stdout.as_bytes(), &sender);
        drop(sender);

        let lines: Vec<Vec<u8>> = lines.iter().collect();
        assert_eq!(lines, [overlong.into_bytes(), b"0".to_vec()]);
    }

    #[test]
    fn read_tail_keeps_the_last_bytes_of_a_pipe() {
        let mut written = vec![b'y'; 100_000];
        written.extend_from_slice(b"END");

        let tail = read_tail(written.as_slice(), 3).expect("the read succeeds");

        assert_eq!(tail, b"END");
    }
}
