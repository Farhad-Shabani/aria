//! The macOS text field a latency trial types into, and the edits it saw.
//!
//! The target is a one-window app the bench compiles and launches. It stamps
//! every text change on `CLOCK_UPTIME_RAW` and answers over a socket pair, so
//! no other process can reset it or read its text.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use aria_bench_driver::OutputEdit;
use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::process::{ChildProcess, ChildProcessError, WaitOutcome};
use serde::Deserialize;
use serde_json::{Value, json};

const SOURCE: &str = include_str!("target.swift");
const MAX_REPLY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 512 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const COMPILE_TIMEOUT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(10);

pub struct Target {
    process: ChildProcess,
    connection: BufReader<UnixStream>,
    _directory: tempfile::TempDir,
    trial: u64,
    pid: u32,
}

/// What the field held when a trial closed, and every edit that built it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub edits: Vec<OutputEdit>,
    pub final_text: String,
}

/// The text field a field run types into: the target app, or a stand-in in
/// tests. One trial at a time: reset, then seal, before the next reset.
pub trait Field {
    /// The process the driver may type into.
    fn pid(&self) -> u32;

    /// Empties the field and takes keyboard focus for the next trial.
    fn reset(&mut self) -> Result<(), TargetError>;

    /// Waits until the field's text satisfies `received`, then returns every
    /// edit since the reset.
    fn seal(
        &mut self,
        deadline: Instant,
        cancel: &CancelToken,
        received: impl Fn(&str) -> bool,
    ) -> Result<Sealed, SealError>;

    fn finish(self) -> Result<(), TargetError>;
}

/// Why the field target failed.
#[derive(Debug, thiserror::Error)]
pub enum TargetError {
    #[error("failed to compile the field target")]
    Compile(#[source] io::Error),
    #[error("failed to start the field target")]
    Spawn(#[source] io::Error),
    #[error("the field target's process failed")]
    Process(#[source] ChildProcessError),
    #[error("the field target's connection failed or timed out")]
    Connection(#[source] io::Error),
    #[error("the field target {0}")]
    Protocol(String),
    #[error("the field target did not get keyboard focus; keep the desktop idle")]
    Focus,
    #[error("the field target was cancelled")]
    Cancelled,
}

/// Why a trial's field could not be sealed.
#[derive(Debug, thiserror::Error)]
pub enum SealError {
    /// The field stayed healthy, but the posted text never arrived.
    #[error("the field did not receive the posted text in time")]
    Unreceived,
    /// A key posted then may have gone to another app.
    #[error("the field lost keyboard focus; keep the desktop idle")]
    FocusLost,
    #[error(transparent)]
    Target(#[from] TargetError),
}

impl Target {
    pub fn launch(cancel: &CancelToken) -> Result<Self, TargetError> {
        if !cfg!(target_os = "macos") {
            return Err(TargetError::Spawn(io::Error::new(
                io::ErrorKind::Unsupported,
                "the field target requires macOS",
            )));
        }
        let directory = tempfile::tempdir().map_err(TargetError::Compile)?;
        let source = directory.path().join("target.swift");
        std::fs::write(&source, SOURCE).map_err(TargetError::Compile)?;
        let binary = directory.path().join("latency-target");
        let mut compiler = ChildProcess::spawn(
            Command::new("/usr/bin/xcrun")
                .args(["swiftc", "-swift-version", "6", "-O"])
                .arg(&source)
                .arg("-o")
                .arg(&binary)
                .stdin(Stdio::null()),
        )
        .map_err(TargetError::Compile)?;
        let compiled = compiler
            .wait_until(Instant::now() + COMPILE_TIMEOUT, || cancel.is_cancelled())
            .map_err(TargetError::Process)?;
        if matches!(compiled, WaitOutcome::Cancelled) {
            return Err(TargetError::Cancelled);
        }
        if !matches!(compiled, WaitOutcome::Exited(status) if status.success()) {
            return Err(TargetError::Compile(io::Error::other(
                "swiftc failed or ran out of time",
            )));
        }
        let (connection, child) = UnixStream::pair().map_err(TargetError::Spawn)?;
        connection
            .set_read_timeout(Some(RESPONSE_TIMEOUT))
            .and_then(|()| connection.set_write_timeout(Some(RESPONSE_TIMEOUT)))
            .map_err(TargetError::Spawn)?;
        let stdin = child.try_clone().map_err(TargetError::Spawn)?;
        let process = ChildProcess::spawn(
            Command::new(binary)
                .stdin(Stdio::from(OwnedFd::from(stdin)))
                .stdout(Stdio::from(OwnedFd::from(child))),
        )
        .map_err(TargetError::Spawn)?;
        let mut target = Self {
            process,
            connection: BufReader::new(connection),
            _directory: directory,
            trial: 0,
            pid: 0,
        };
        target.await_reply(cancel)?;
        let ready = target.receive()?;
        if ready.trial != 0 || ready.pid == 0 {
            return Err(protocol("started without an identity"));
        }
        target.pid = ready.pid;
        Ok(target)
    }

    /// Waits as long as one reply may take for the next to start arriving,
    /// checking `cancel` every poll.
    fn await_reply(&mut self, cancel: &CancelToken) -> Result<(), TargetError> {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let set_timeout = |connection: &BufReader<UnixStream>, timeout| {
            connection
                .get_ref()
                .set_read_timeout(Some(timeout))
                .map_err(TargetError::Connection)
        };
        set_timeout(&self.connection, POLL)?;
        let started = loop {
            if cancel.is_cancelled() {
                break Err(TargetError::Cancelled);
            }
            match self.connection.fill_buf() {
                Ok(_) => break Ok(()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) && Instant::now() < deadline => {}
                Err(error) => break Err(TargetError::Connection(error)),
            }
        };
        set_timeout(&self.connection, RESPONSE_TIMEOUT)?;
        started
    }

    fn snapshot(&mut self) -> Result<Snapshot, TargetError> {
        self.send(&json!({"op": "snapshot", "trial": self.trial}))?;
        let snapshot = self.receive()?;
        snapshot.check(self.pid, self.trial)?;
        Ok(snapshot)
    }

    fn send(&mut self, request: &Value) -> Result<(), TargetError> {
        let mut frame = serde_json::to_vec(request)
            .map_err(|error| protocol(&format!("request can't be encoded: {error}")))?;
        if frame.len() >= MAX_REQUEST_BYTES {
            return Err(protocol("request exceeds its limit"));
        }
        frame.push(b'\n');
        self.connection
            .get_mut()
            .write_all(&frame)
            .map_err(TargetError::Connection)
    }

    fn receive(&mut self) -> Result<Snapshot, TargetError> {
        let reply = read_reply(&mut self.connection)?;
        if let Some(error) = reply.get("error") {
            return Err(protocol(&format!(
                "failed: {}",
                error.as_str().unwrap_or("invalid error reply")
            )));
        }
        serde_json::from_value(reply)
            .map_err(|error| protocol(&format!("sent an invalid reply: {error}")))
    }
}

impl Field for Target {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn reset(&mut self) -> Result<(), TargetError> {
        self.trial += 1;
        self.send(&json!({
            "op": "reset", "trial": self.trial, "text": "",
            "selection_location": 0, "selection_length": 0,
        }))?;
        self.receive()?.check_reset(self.pid, self.trial)
    }

    /// Fails as soon as the field loses focus, and with `Unreceived` once
    /// `deadline` passes without the text.
    fn seal(
        &mut self,
        deadline: Instant,
        cancel: &CancelToken,
        received: impl Fn(&str) -> bool,
    ) -> Result<Sealed, SealError> {
        loop {
            if cancel.is_cancelled() {
                return Err(TargetError::Cancelled.into());
            }
            let sealed = self.snapshot()?.seal()?;
            if received(&sealed.final_text) {
                return Ok(sealed);
            }
            if Instant::now() >= deadline {
                return Err(SealError::Unreceived);
            }
            std::thread::sleep(POLL);
        }
    }

    fn finish(mut self) -> Result<(), TargetError> {
        self.send(&json!({"op": "quit"}))?;
        let reply = read_reply(&mut self.connection)?;
        if reply["ok"] != true {
            return Err(protocol("did not acknowledge quit"));
        }
        let exited = self
            .process
            .wait_until(Instant::now() + Duration::from_secs(5), || false)
            .map_err(TargetError::Process)?;
        if !matches!(exited, WaitOutcome::Exited(status) if status.success()) {
            return Err(protocol("did not exit cleanly"));
        }
        Ok(())
    }
}

fn protocol(reason: &str) -> TargetError {
    TargetError::Protocol(reason.to_owned())
}

fn read_reply(reader: &mut impl BufRead) -> Result<Value, TargetError> {
    let mut frame = Vec::new();
    reader
        .take(MAX_REPLY_BYTES)
        .read_until(b'\n', &mut frame)
        .map_err(TargetError::Connection)?;
    if frame.len() >= MAX_REPLY_BYTES as usize || frame.last() != Some(&b'\n') {
        return Err(protocol(
            "closed its connection or exceeded the reply limit",
        ));
    }
    serde_json::from_slice(&frame).map_err(|error| protocol(&format!("sent no JSON: {error}")))
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    pid: u32,
    trial: u64,
    uptime_ns: u64,
    text: String,
    active: bool,
    focus_lost: bool,
    edits: Vec<TargetEdit>,
}

#[derive(Debug, Deserialize)]
struct TargetEdit {
    uptime_ns: u64,
    location: usize,
    length: usize,
    inserted: String,
}

impl Snapshot {
    fn check(&self, pid: u32, trial: u64) -> Result<(), TargetError> {
        if self.pid != pid || self.trial != trial {
            return Err(protocol("sent a stale or foreign reply"));
        }
        Ok(())
    }

    /// A reset is ready for typing only once its field is empty and holds
    /// keyboard focus.
    fn check_reset(&self, pid: u32, trial: u64) -> Result<(), TargetError> {
        self.check(pid, trial)?;
        if !self.text.is_empty() || !self.edits.is_empty() {
            return Err(protocol("did not empty its field"));
        }
        if !self.active || self.focus_lost {
            return Err(TargetError::Focus);
        }
        Ok(())
    }

    fn seal(self) -> Result<Sealed, SealError> {
        if !self.active || self.focus_lost {
            return Err(SealError::FocusLost);
        }
        if self
            .edits
            .iter()
            .any(|edit| edit.uptime_ns > self.uptime_ns)
        {
            return Err(protocol(&format!(
                "stamped an edit of trial {} after the snapshot that holds it",
                self.trial
            ))
            .into());
        }
        Ok(Sealed {
            edits: self
                .edits
                .into_iter()
                .map(|edit| OutputEdit {
                    at_ns: edit.uptime_ns,
                    replaced: edit.location..edit.location + edit.length,
                    inserted: edit.inserted,
                })
                .collect(),
            final_text: self.text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(active: bool, focus_lost: bool, edit_ns: u64) -> Snapshot {
        Snapshot {
            pid: 7,
            trial: 2,
            uptime_ns: 100,
            text: "hé🙂".to_owned(),
            active,
            focus_lost,
            edits: vec![TargetEdit {
                uptime_ns: edit_ns,
                location: 0,
                length: 0,
                inserted: "hé🙂".to_owned(),
            }],
        }
    }

    #[test]
    fn a_sealed_trial_keeps_every_edit_on_the_target_clock() {
        assert_eq!(
            snapshot(true, false, 90).seal().unwrap(),
            Sealed {
                edits: vec![OutputEdit {
                    at_ns: 90,
                    replaced: 0..0,
                    inserted: "hé🙂".to_owned(),
                }],
                final_text: "hé🙂".to_owned(),
            }
        );
    }

    #[test]
    fn a_trial_that_lost_focus_or_its_clock_cannot_be_sealed() {
        assert!(snapshot(true, true, 90).seal().is_err());
        assert!(snapshot(false, false, 90).seal().is_err());
        assert!(snapshot(true, false, 110).seal().is_err());
    }

    #[test]
    fn a_reply_from_another_trial_or_process_is_refused() {
        let reply = snapshot(true, false, 90);
        assert!(reply.check(7, 2).is_ok());
        assert!(reply.check(7, 1).is_err());
        assert!(reply.check(8, 2).is_err());
    }

    #[test]
    fn a_reset_without_keyboard_focus_is_not_ready_for_typing() {
        let reset = |active, focus_lost| Snapshot {
            text: String::new(),
            edits: Vec::new(),
            ..snapshot(active, focus_lost, 0)
        };

        assert!(reset(true, false).check_reset(7, 2).is_ok());
        assert!(matches!(
            reset(false, false).check_reset(7, 2),
            Err(TargetError::Focus)
        ));
        assert!(matches!(
            reset(true, true).check_reset(7, 2),
            Err(TargetError::Focus)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_cancelled_run_stops_compiling_the_target() {
        let cancel = CancelToken::new();
        cancel.cancel();

        let launched = Target::launch(&cancel);

        assert!(
            matches!(launched, Err(TargetError::Cancelled)),
            "{:?}",
            launched.err()
        );
    }

    /// A target on one end of a socket pair, whose process idles. The other
    /// end plays the target app.
    fn connected() -> (Target, UnixStream) {
        let (connection, app) = UnixStream::pair().unwrap();
        connection.set_read_timeout(Some(RESPONSE_TIMEOUT)).unwrap();
        let target = Target {
            process: ChildProcess::spawn(Command::new("/bin/sleep").arg("60")).unwrap(),
            connection: BufReader::new(connection),
            _directory: tempfile::tempdir().unwrap(),
            trial: 1,
            pid: 7,
        };
        (target, app)
    }

    #[test]
    fn a_cancelled_run_stops_waiting_for_the_target_to_start() {
        let (mut target, _silent) = connected();
        let cancel = CancelToken::new();
        cancel.cancel();
        let started = Instant::now();

        let waited = target.await_reply(&cancel);

        assert!(matches!(waited, Err(TargetError::Cancelled)), "{waited:?}");
        assert!(started.elapsed() < RESPONSE_TIMEOUT);
    }

    #[test]
    fn a_cancelled_run_stops_waiting_for_the_field_to_receive() {
        let (mut target, app) = connected();
        std::thread::spawn(move || {
            let mut replies = app.try_clone().unwrap();
            for _ in BufReader::new(app).lines().map_while(Result::ok) {
                let reply = json!({
                    "pid": 7, "trial": 1, "uptime_ns": 100, "text": "",
                    "active": true, "focus_lost": false, "edits": [],
                });
                if writeln!(replies, "{reply}").is_err() {
                    return;
                }
            }
        });
        let cancel = CancelToken::new();
        let cancelling = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cancelling.cancel();
        });

        let sealed = target.seal(Instant::now() + RESPONSE_TIMEOUT, &cancel, |_| false);

        assert!(
            matches!(sealed, Err(SealError::Target(TargetError::Cancelled))),
            "{sealed:?}"
        );
    }

    /// Resets the field to `text` with `selection` chosen, where a trial's
    /// reset leaves it empty.
    #[cfg(target_os = "macos")]
    fn reset_to(target: &mut Target, text: &str, selection: std::ops::Range<usize>) {
        target.trial += 1;
        target
            .send(&json!({
                "op": "reset", "trial": target.trial, "text": text,
                "selection_location": selection.start, "selection_length": selection.len(),
            }))
            .unwrap();
        let reset = target.receive().unwrap();
        reset.check(target.pid, target.trial).unwrap();
        assert!(reset.active && !reset.focus_lost, "{reset:?}");
        assert_eq!(reset.text, text);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "needs an idle desktop and Accessibility permission for the test executable"]
    fn the_target_receives_unicode_and_replaced_selections_and_sees_focus_loss() {
        use aria_platform::accessibility::Trust;
        use aria_platform::delivery::{DeliveryError, DeliveryFactory, OutputMode, TextDelivery};

        assert!(
            Trust::in_process().is_trusted(),
            "grant Accessibility permission to the test executable first"
        );
        let never = CancelToken::never();
        let soon = || Instant::now() + Duration::from_secs(5);
        let delivery = DeliveryFactory::detect(std::path::Path::new("/"))
            .create(Duration::from_secs(2))
            .unwrap();
        let mut target = Target::launch(&never).unwrap();

        target.reset().unwrap();
        let prepared = delivery.prepare(OutputMode::Insert, || false).unwrap();
        let first = "hé🙂 فارسی — a long Unicode segment";
        let second = " followed by another segment";
        delivery.deliver(&prepared, first, || false).unwrap();
        delivery.deliver(&prepared, second, || false).unwrap();
        let both = format!("{first}{second}");
        let sealed = target.seal(soon(), &never, |text| text == both).unwrap();
        assert_eq!(sealed.final_text, both);

        reset_to(&mut target, "🙂 OLD suffix", 3..6);
        let prepared = delivery.prepare(OutputMode::Insert, || false).unwrap();
        delivery.deliver(&prepared, "hé🙂", || false).unwrap();
        let replaced = "🙂 hé🙂 suffix";
        let sealed = target
            .seal(soon(), &never, |text| text == replaced)
            .unwrap();
        assert_eq!(sealed.final_text, replaced);

        let mut other = Target::launch(&never).unwrap();
        other.reset().unwrap();
        assert!(matches!(
            delivery.deliver(&prepared, "must not arrive", || false),
            Err(DeliveryError::TargetChanged)
        ));
        let snapshot = target.snapshot().unwrap();
        assert!(snapshot.focus_lost);
        assert_eq!(snapshot.text, replaced);
        assert!(other.snapshot().unwrap().text.is_empty());
        other.finish().unwrap();
        target.reset().unwrap();
        assert!(target.snapshot().unwrap().text.is_empty());
        target.finish().unwrap();
    }
}
