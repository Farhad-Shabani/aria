use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use aria_platform::app_audio;
use aria_platform::system_audio::{self, Process, TapReader};
use aria_primitives::error_chain;
use cidre::core_audio::{self as ca, aggregate_device_keys as aggregate, hardware};
use cidre::{cf, ns, os};

/// Silences other apps while it lives. This process stays audible for its
/// cues. Apps using the microphone when it starts, such as a call, stay
/// audible.
pub(super) struct OutputMute {
    restore: Option<Box<dyn FnOnce() + Send>>,
}

impl fmt::Debug for OutputMute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("OutputMute").finish_non_exhaustive()
    }
}

impl OutputMute {
    /// `in_call` is the ID of an app whose call goes on, which can use no
    /// microphone while the person is muted there.
    pub(super) fn acquire(in_call: Option<&str>) -> Option<Self> {
        let started = Instant::now();
        match mute_other_apps(in_call) {
            Ok(muted) => {
                tracing::debug!(
                    elapsed_ms = started.elapsed().as_millis(),
                    "muted other apps"
                );
                Some(Self::with_restore(move || drop(muted)))
            }
            Err(error) => {
                tracing::warn!(%error, "could not mute other apps; recording continues");
                None
            }
        }
    }

    pub(super) fn with_restore(restore: impl FnOnce() + Send + 'static) -> Self {
        Self {
            restore: Some(Box::new(restore)),
        }
    }
}

impl Drop for OutputMute {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            restore();
        }
    }
}

/// Where a mute lands once it's ready. A released slot stays empty, so a
/// mute that lands after the recording ended restores at once.
#[derive(Debug, Default)]
pub(super) struct OutputSlot {
    mute: Option<OutputMute>,
    is_released: bool,
}

#[cfg(test)]
impl OutputSlot {
    /// Puts `mute` in the slot, as a mute that already landed.
    pub(super) fn hold(slot: &Mutex<Self>, mute: OutputMute) {
        lock(slot).mute = Some(mute);
    }

    pub(super) fn is_muted(slot: &Mutex<Self>) -> bool {
        lock(slot).mute.is_some()
    }
}

/// How long a start waits for other apps to go quiet. Past it, recording
/// starts anyway and the mute lands once it's ready.
const MUTE_WAIT: Duration = Duration::from_millis(150);

impl OutputSlot {
    /// Mutes other apps on a thread of its own, since CoreAudio can be slow,
    /// and waits up to `MUTE_WAIT` for it.
    pub(super) fn mute(
        slot: &Arc<Mutex<Self>>,
        acquire: impl FnOnce() -> Option<OutputMute> + Send + 'static,
        recording: super::RecordingId,
    ) {
        let (muted, waiting) = mpsc::channel();
        let landing = Arc::clone(slot);
        let spawned = thread::Builder::new()
            .name("aria-output-mute".into())
            .spawn(move || {
                let mute = acquire();
                let mut slot = lock(&landing);
                if !slot.is_released {
                    slot.mute = mute;
                }
                drop(slot);
                let _ = muted.send(());
            });
        match spawned {
            Ok(_) => {
                if waiting.recv_timeout(MUTE_WAIT).is_err() {
                    tracing::warn!(
                        %recording,
                        "muting other apps is slow; recording starts without waiting"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not mute other apps; recording continues");
            }
        }
    }

    /// Restores the sound, and keeps a mute that lands later out. Holds the
    /// slot until the native restore finishes.
    pub(super) fn release(slot: &Mutex<Self>) {
        let mut slot = lock(slot);
        slot.is_released = true;
        drop(slot.mute.take());
    }
}

fn lock(slot: &Mutex<OutputSlot>) -> MutexGuard<'_, OutputSlot> {
    slot.lock().unwrap_or_else(|poisoned| {
        tracing::error!("the output mute lock was poisoned; recovering");
        poisoned.into_inner()
    })
}

#[derive(Debug, thiserror::Error)]
enum MuteError {
    #[error("CoreAudio refused: {0}")]
    Native(#[from] os::Error),
    #[error("{}", error_chain(.0))]
    Processes(#[from] system_audio::Error),
    /// Excluding an unknown process excludes nothing, so the tap would mute
    /// Aria's own cues too.
    #[error("CoreAudio doesn't know this process yet")]
    UnknownProcess,
}

/// A process tap mutes only while a running device reads it, so a private
/// aggregate device holds the tap and runs. Both belong to this process, so
/// the sound comes back if it dies.
fn mute_other_apps(in_call: Option<&str>) -> Result<TapReader, MuteError> {
    let tap = tap_all_but_spared(in_call)?;
    let mut reader = TapReader::new(aggregate_reading(&tap)?, tap);
    reader.start(None)?;
    Ok(reader)
}

fn tap_all_but_spared(in_call: Option<&str>) -> Result<ca::TapGuard, MuteError> {
    let pid = ns::ProcessInfo::current().process_id();
    let process = ca::Process::with_pid(pid)?;
    if process.0 == ca::Obj::UNKNOWN {
        return Err(MuteError::UnknownProcess);
    }
    once_more_if_stale(|| {
        let (processes, inputs): (Vec<_>, Vec<_>) = Process::list()?
            .into_iter()
            .filter_map(|other| Some((other, microphone_use(other.records())?)))
            .unzip();
        let listed: Vec<_> = processes
            .iter()
            .zip(inputs)
            .zip(app_audio::app_ids(&processes))
            .map(|((process, input), app)| ListedProcess {
                object: process.object(),
                input,
                app,
            })
            .collect();
        let spared: Vec<_> = spared(process.0.0, in_call, &listed)
            .into_iter()
            .map(ns::Number::with_u32)
            .collect();
        let spared: Vec<_> = spared.iter().map(AsRef::as_ref).collect();
        let mut description = ca::TapDesc::with_stereo_global_tap_excluding_processes(
            &ns::Array::from_slice(&spared),
        );
        description.set_private(true);
        description.set_mute_behavior(ca::TapMuteBehavior::Muted);
        Ok(description.create_process_tap()?)
    })
}

/// A spared process can quit between the listing and the tap, and CoreAudio
/// then refuses the tap for its stale id. A fresh listing leaves it out.
fn once_more_if_stale<T>(
    mut attempt: impl FnMut() -> Result<T, MuteError>,
) -> Result<T, MuteError> {
    match attempt() {
        Err(MuteError::Native(error)) if error == ca::hardware_err::BAD_OBJ => attempt(),
        result => result,
    }
}

/// None for a process that quit after the listing: it has no sound to spare.
fn microphone_use(answer: Result<Option<bool>, system_audio::Error>) -> Option<Input> {
    match answer {
        Ok(Some(true)) => Some(Input::Running),
        Ok(Some(false)) => Some(Input::Stopped),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(error = %error_chain(&error), "could not tell whether a process uses the microphone; leaving it audible");
            Some(Input::Unknown)
        }
    }
}

#[derive(Debug)]
struct ListedProcess {
    object: u32,
    input: Input,
    /// `None` when that isn't known.
    app: Option<String>,
}

/// Unknown is spared, so a failed query can't silence a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    Running,
    Stopped,
    Unknown,
}

/// One app can record in one process and play in another.
fn spared(this_process: u32, in_call: Option<&str>, listed: &[ListedProcess]) -> Vec<u32> {
    let others = || listed.iter().filter(|other| other.object != this_process);
    let audible: HashSet<_> = others()
        .filter(|other| other.input != Input::Stopped)
        .filter_map(|other| other.app.as_deref())
        .chain(in_call)
        .collect();
    let is_spared = |other: &&ListedProcess| {
        let is_of_audible = |app: &str| audible.contains(app);
        other.input != Input::Stopped || other.app.as_deref().is_some_and(is_of_audible)
    };
    let spared = others().filter(is_spared).map(|other| other.object);
    std::iter::once(this_process).chain(spared).collect()
}

/// The output device drives the IO cycle; a tap alone never runs it.
fn aggregate_reading(tap: &ca::TapGuard) -> os::Result<ca::AggregateDevice> {
    let output = ca::System::default_output_device()?.uid()?;
    let output_entry =
        cf::DictionaryOf::with_keys_values(&[ca::sub_device_keys::uid()], &[output.as_type_ref()]);
    let tap_uid = tap.uid()?;
    let tap_entry = cf::DictionaryOf::with_keys_values(
        &[hardware::sub_tap_keys::uid()],
        &[tap_uid.as_type_ref()],
    );
    let sub_devices = cf::ArrayOf::from_slice(&[output_entry.as_ref()]);
    let taps = cf::ArrayOf::from_slice(&[tap_entry.as_ref()]);
    let uid = cf::Uuid::new().to_cf_string();
    let description = cf::DictionaryOf::with_keys_values(
        &[
            aggregate::uid(),
            aggregate::name(),
            aggregate::is_private(),
            aggregate::main_sub_device(),
            aggregate::sub_device_list(),
            aggregate::tap_list(),
            aggregate::tap_auto_start(),
        ],
        &[
            uid.as_type_ref(),
            cf::str!(c"Aria mute"),
            cf::Boolean::value_true(),
            &output,
            sub_devices.as_type_ref(),
            taps.as_type_ref(),
            cf::Boolean::value_true(),
        ],
    );
    ca::AggregateDevice::with_desc(&description)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(object: u32, input: Input, app: &str) -> ListedProcess {
        ListedProcess {
            object,
            input,
            app: Some(app.to_owned()),
        }
    }

    #[test]
    fn the_mute_spares_this_process_and_every_process_of_an_app_that_records() {
        let listed = [
            listed(7, Input::Running, "aria"),
            listed(20, Input::Running, "browser"),
            listed(21, Input::Stopped, "browser"),
            listed(30, Input::Stopped, "music"),
            listed(31, Input::Stopped, "aria"),
        ];

        assert_eq!(spared(7, None, &listed), [7, 20, 21]);
    }

    #[test]
    fn the_mute_spares_a_call_whose_app_let_go_of_the_microphone() {
        let listed = [
            listed(20, Input::Stopped, "meetings"),
            listed(30, Input::Stopped, "music"),
        ];

        assert_eq!(spared(7, Some("meetings"), &listed), [7, 20]);
    }

    #[test]
    fn a_failed_microphone_query_leaves_the_process_audible() {
        let input = microphone_use(Err(system_audio::Error::Failed {
            operation: "read microphone use",
            source: None,
        }))
        .unwrap();
        let listed = [ListedProcess {
            object: 40,
            input,
            app: None,
        }];

        assert_eq!(spared(7, None, &listed), [7, 40]);
    }

    #[test]
    fn a_tap_refused_for_a_stale_process_is_built_once_more() {
        let mut attempts = 0;

        let outcome = once_more_if_stale(|| {
            attempts += 1;
            match attempts {
                1 => Err(MuteError::Native(ca::hardware_err::BAD_OBJ)),
                _ => Ok(attempts),
            }
        });

        assert_eq!(outcome.ok(), Some(2));
    }

    #[test]
    fn a_tap_refused_twice_for_a_stale_process_gives_up() {
        let mut attempts = 0;

        let outcome: Result<(), _> = once_more_if_stale(|| {
            attempts += 1;
            Err(MuteError::Native(ca::hardware_err::BAD_OBJ))
        });

        assert!(outcome.is_err());
        assert_eq!(attempts, 2);
    }

    #[test]
    fn a_tap_refused_for_another_reason_is_not_retried() {
        let mut attempts = 0;

        let outcome: Result<(), _> = once_more_if_stale(|| {
            attempts += 1;
            Err(MuteError::Native(ca::hardware_err::UNKNOWN_PROP))
        });

        assert!(outcome.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    #[ignore = "mutes this Mac's sound; run by hand with music playing"]
    fn other_apps_go_quiet_for_five_seconds() {
        let muted = mute_other_apps(None).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(5));
        drop(muted);
    }
}
