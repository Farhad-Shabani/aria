//! Setup's service step. A restart ends whatever the daemon is doing, Mac
//! Audio included, so setup changes the service only for a reason it can
//! name. Downloaded models and live settings reach a running daemon without
//! one.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use aria_daemon::ExecutableState;
use aria_daemon::ipc::{ClientError, DaemonClient, Liveness, TransportFailure, probe_daemon};
use aria_primitives::error_chain;

use crate::supervisor::{Job, Status, Supervisor, SupervisorError};

use super::settings_file::RestartKeys;

/// How long a daemon that is still starting gets to serve before setup
/// counts it as not answering.
pub(super) const READY_WAIT: Duration = Duration::from_secs(30);
/// How long the daemon gets to read setup's settings write. It polls the
/// file every second.
const SETTINGS_WAIT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(100);

/// What the service step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceChange {
    /// The daemon runs what setup left, so it keeps running.
    Kept,
    /// Nothing ran the daemon, or nothing served from a unit that changed.
    Installed,
    /// The job had no daemon.
    Started,
    /// Never empty.
    Restarted(Vec<RestartReason>),
}

/// Why a serving daemon had to restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartReason {
    /// The supervisor reads a unit only when it loads one.
    UnitChanged,
    /// A program can't swap its own image.
    ExecutableReplaced,
    /// Dotted restart keys whose values differ from the daemon's.
    Settings(Vec<String>),
    /// The job has a process, but no daemon answered in time. It serves
    /// nothing, so restarting it ends nothing.
    NotAnswering,
}

impl ServiceChange {
    /// Whether the change ends a daemon that serves, and with it Mac Audio.
    pub(super) fn ends_daemon(&self) -> bool {
        match self {
            Self::Restarted(reasons) => reasons != &[RestartReason::NotAnswering],
            Self::Kept | Self::Installed | Self::Started => false,
        }
    }
}

/// What the service step decides from.
#[derive(Debug)]
pub(super) struct Facts {
    job: Job,
    /// Always false for Aria.app's job, whose unit setup never writes.
    unit_changed: bool,
    daemon: Daemon,
}

#[derive(Debug)]
pub(super) enum Daemon {
    /// None serves: none runs, or one never got ready.
    Absent,
    Serving {
        /// `None` when the daemon can't tell.
        executable: Option<ExecutableState>,
        restart_keys: Vec<String>,
    },
}

pub(super) fn decide(facts: &Facts) -> ServiceChange {
    let (executable, restart_keys) = match (facts.job, &facts.daemon) {
        (Job::Absent, _) => return ServiceChange::Installed,
        (Job::Idle | Job::Running(_), Daemon::Absent) if facts.unit_changed => {
            return ServiceChange::Installed;
        }
        (Job::Idle, _) => return ServiceChange::Started,
        (Job::Running(_), Daemon::Absent) => {
            return ServiceChange::Restarted(vec![RestartReason::NotAnswering]);
        }
        (
            Job::Running(_),
            Daemon::Serving {
                executable,
                restart_keys,
            },
        ) => (executable, restart_keys),
    };
    let mut reasons = Vec::new();
    if facts.unit_changed {
        reasons.push(RestartReason::UnitChanged);
    }
    if *executable == Some(ExecutableState::Replaced) {
        reasons.push(RestartReason::ExecutableReplaced);
    }
    if !restart_keys.is_empty() {
        reasons.push(RestartReason::Settings(restart_keys.clone()));
    }
    if reasons.is_empty() {
        ServiceChange::Kept
    } else {
        ServiceChange::Restarted(reasons)
    }
}

/// Whether the step would end a serving daemon, from the service as setup
/// last saw it and whether the settings write will change a restart key.
/// Judged before the downloads, so none is fetched only for the step to
/// refuse.
pub(super) fn would_end_daemon(
    status: &Status,
    planned: RestartKeys,
) -> Result<bool, SupervisorError> {
    let facts = gather(
        status,
        || Supervisor::open()?.unit_changed(),
        Duration::ZERO,
        None,
    )?;
    let serving = matches!(facts.daemon, Daemon::Serving { .. });
    Ok(decide(&facts).ends_daemon() || (serving && planned == RestartKeys::Changed))
}

/// A daemon that is still starting gets `ready_wait` to serve. `written` is
/// the revision of setup's settings write, which the daemon gets a moment to
/// read before it reports its restart keys.
pub(super) fn gather(
    status: &Status,
    unit_changed: impl FnOnce() -> Result<bool, SupervisorError>,
    ready_wait: Duration,
    written: Option<u64>,
) -> Result<Facts, SupervisorError> {
    let unit_changed = match status.job {
        // Nothing runs the unit, so it is written either way.
        Job::Absent => true,
        Job::Idle | Job::Running(_) => !status.app_agent && unit_changed()?,
    };
    let daemon = match status.job {
        Job::Running(_) => serving(status, unit_changed, ready_wait, written),
        Job::Absent | Job::Idle => Daemon::Absent,
    };
    Ok(Facts {
        job: status.job,
        unit_changed,
        daemon,
    })
}

/// Restarts, installs, or starts the daemon as `change` says.
pub(super) fn act(
    supervisor: &Supervisor,
    change: &ServiceChange,
) -> Result<Status, SupervisorError> {
    match change {
        ServiceChange::Kept => supervisor.status(),
        ServiceChange::Installed => supervisor.reinstall(),
        ServiceChange::Started => supervisor.start(),
        ServiceChange::Restarted(reasons) if reasons.contains(&RestartReason::UnitChanged) => {
            supervisor.reinstall()
        }
        ServiceChange::Restarted(_) => supervisor.restart(),
    }
}

fn serving(
    status: &Status,
    unit_changed: bool,
    ready_wait: Duration,
    written: Option<u64>,
) -> Daemon {
    let Some(client) = ready(&status.socket, ready_wait) else {
        return Daemon::Absent;
    };
    let executable = match client.executable_state() {
        Ok(state) => state,
        // A daemon older than this setup lacks the call. Under the CLI's
        // own unchanged unit it runs this very file, so it was replaced.
        Err(ClientError::Transport {
            kind: TransportFailure::Unimplemented,
            ..
        }) if !status.app_agent && !unit_changed => Some(ExecutableState::Replaced),
        Err(error) => {
            tracing::warn!(error = %error_chain(&error), "couldn't ask the daemon about its executable");
            None
        }
    };
    let restart_keys = restart_keys(&client, written);
    Daemon::Serving {
        executable,
        restart_keys,
    }
}

fn ready(socket: &Path, wait: Duration) -> Option<DaemonClient> {
    let deadline = Instant::now() + wait;
    loop {
        match probe_daemon(socket) {
            Ok(Liveness::Ready(client)) => return Some(client),
            Ok(Liveness::Starting(_)) if Instant::now() < deadline => thread::sleep(POLL),
            Ok(Liveness::Starting(_) | Liveness::NotRunning(_)) => return None,
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "couldn't reach the daemon");
                return None;
            }
        }
    }
}

/// The restart keys the daemon holds at values the file no longer has,
/// once its revision shows it has read `written`.
fn restart_keys(client: &DaemonClient, written: Option<u64>) -> Vec<String> {
    let deadline = Instant::now() + SETTINGS_WAIT;
    loop {
        let status = match client.settings_status() {
            Ok(status) => status,
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "couldn't ask the daemon about its settings");
                return Vec::new();
            }
        };
        match written {
            Some(revision) if status.revision != revision && Instant::now() < deadline => {
                thread::sleep(POLL);
            }
            Some(revision) if status.revision != revision => {
                tracing::warn!("the daemon hasn't read setup's settings write yet");
                return status.restart_required;
            }
            Some(_) | None => return status.restart_required,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serving(executable: Option<ExecutableState>, restart_keys: &[&str]) -> Daemon {
        Daemon::Serving {
            executable,
            restart_keys: restart_keys.iter().map(|key| (*key).to_owned()).collect(),
        }
    }

    fn change(job: Job, unit_changed: bool, daemon: Daemon) -> ServiceChange {
        decide(&Facts {
            job,
            unit_changed,
            daemon,
        })
    }

    const CURRENT: Option<ExecutableState> = Some(ExecutableState::Current);

    #[test]
    fn a_serving_daemon_with_nothing_pending_keeps_running() {
        assert_eq!(
            change(Job::Running(7), false, serving(CURRENT, &[])),
            ServiceChange::Kept
        );
        assert_eq!(
            change(Job::Running(7), false, serving(None, &[])),
            ServiceChange::Kept,
            "an executable the daemon can't read is no reason"
        );
    }

    #[test]
    fn a_job_without_a_serving_daemon_is_installed_or_started() {
        assert_eq!(
            change(Job::Absent, false, Daemon::Absent),
            ServiceChange::Installed
        );
        assert_eq!(
            change(Job::Idle, false, Daemon::Absent),
            ServiceChange::Started
        );
        assert_eq!(
            change(Job::Idle, true, Daemon::Absent),
            ServiceChange::Installed
        );
        assert_eq!(
            change(Job::Running(7), true, Daemon::Absent),
            ServiceChange::Installed,
            "a daemon that never served loses nothing"
        );
    }

    #[test]
    fn a_running_job_whose_daemon_never_answers_restarts_without_ending_one() {
        let change = change(Job::Running(7), false, Daemon::Absent);

        assert_eq!(
            change,
            ServiceChange::Restarted(vec![RestartReason::NotAnswering])
        );
        assert!(!change.ends_daemon(), "it serves no Mac Audio session");
    }

    #[test]
    fn each_reason_restarts_a_serving_daemon_and_is_named() {
        assert_eq!(
            change(
                Job::Running(7),
                true,
                serving(Some(ExecutableState::Replaced), &["wake.enabled"])
            ),
            ServiceChange::Restarted(vec![
                RestartReason::UnitChanged,
                RestartReason::ExecutableReplaced,
                RestartReason::Settings(vec!["wake.enabled".to_owned()]),
            ])
        );
        assert_eq!(
            change(Job::Running(7), false, serving(CURRENT, &["tts.backend"])),
            ServiceChange::Restarted(vec![RestartReason::Settings(vec![
                "tts.backend".to_owned()
            ])])
        );
    }

    #[test]
    fn only_a_restart_ends_the_daemon() {
        assert!(ServiceChange::Restarted(vec![RestartReason::UnitChanged]).ends_daemon());
        for change in [
            ServiceChange::Kept,
            ServiceChange::Installed,
            ServiceChange::Started,
        ] {
            assert!(!change.ends_daemon(), "{change:?}");
        }
    }
}
