//! The daemon's cache of the file. A 1 s stat poll reloads it on change, and
//! every reload or write re-arms the live watches.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::document::{self, Loaded, SettingsFile, Stamp, Text};
use super::write::{self, Refusal, Settled};
use super::{
    Apply, CheckedSettings, Key, Patch, Revision, SettingsError, SettingsFault, SettingsStatus,
    Written,
};
use super::{CallAlertSettings, CallNote, Directory, Microphone};
use aria_platform::hotkey::AriaKey;
use aria_primitives::error_chain;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const START_READ_ATTEMPTS: usize = 3;
/// A reload that undoes a key written this recently is an editor saving a
/// stale buffer over the daemon's write.
const REVERT_WINDOW: Duration = Duration::from_secs(10);

/// The restart-marked values the daemon started with. Engines keep these
/// until a restart; a reload only compares against them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StartupSettings(BTreeMap<Key, serde_json::Value>);

impl StartupSettings {
    fn freeze(settings: &SettingsFile) -> Self {
        let values = settings.values();
        Self(
            Key::ALL
                .iter()
                .copied()
                .filter(|key| key.apply() == Apply::Restart)
                .map(|key| (key, document::value_at(&values, key)))
                .collect(),
        )
    }

    fn restart_required(&self, settings: &SettingsFile, home: &Path) -> Vec<Key> {
        let values = settings.values();
        self.0
            .iter()
            .filter(|(key, frozen)| {
                document::effective_at(&values, **key, home)
                    != document::or_default((*frozen).clone(), **key, home)
            })
            .map(|(key, _frozen)| *key)
            .collect()
    }

    /// `current` with every restart key put back to its startup value.
    ///
    /// No rule joins a restart key to a live key, so the mix passes the
    /// check whenever both files did.
    fn apply(&self, current: &SettingsFile) -> Result<CheckedSettings, SettingsError> {
        let mut values = current.values();
        for (key, frozen) in &self.0 {
            document::replace_at(&mut values, *key, frozen.clone());
        }
        CheckedSettings::new(serde_json::from_value(values).map_err(SettingsError::Freeze)?)
    }
}

struct RecentWrite {
    key: Key,
    value: serde_json::Value,
    at: Instant,
}

struct State {
    /// The last valid file.
    loaded: Arc<Loaded>,
    // A watch can coalesce an opt-out with the next opt-in.
    note_refusals: u64,
    /// What operations read: live keys from `loaded`, restart keys from the
    /// startup snapshot.
    effective: Arc<CheckedSettings>,
    stamp: Option<Stamp>,
    recent: Vec<RecentWrite>,
}

pub struct CallNoteSettings {
    settings: Arc<CheckedSettings>,
    pub refusals: u64,
}

impl CallNoteSettings {
    pub fn prompt(&self) -> &CallNote {
        &self.settings.choices().call_note
    }
}

pub struct SettingsCache {
    path: PathBuf,
    home: PathBuf,
    startup: StartupSettings,
    state: Mutex<State>,
    aria_key: watch::Sender<AriaKey>,
    microphone: watch::Sender<Microphone>,
    hold_microphone: watch::Sender<bool>,
    project_vocabulary: watch::Sender<Option<Directory>>,
    call_alerts: watch::Sender<CallAlertSettings>,
    status: watch::Sender<SettingsStatus>,
}

#[derive(Debug)]
pub enum Reload {
    Unchanged,
    Reloaded {
        restart_required: Vec<Key>,
        /// Keys the daemon wrote in the last 10 s that the file no longer
        /// holds that way.
        reverted: Vec<Key>,
    },
    /// The file is invalid; the last good values stand.
    Invalid(SettingsError),
}

impl SettingsCache {
    /// Reads the file once. An invalid file is fatal here, with its position.
    pub fn open(path: PathBuf, home: PathBuf) -> Result<Self, SettingsError> {
        let text = text_at_start(&path)?;
        let stamp = text.as_ref().map(|text| text.stamp);
        let loaded = Loaded::parse(text.as_ref().map_or("", |text| &text.raw), &home)?;
        let (aria_key, _) = watch::channel(loaded.settings.aria_key());
        let (microphone, _) = watch::channel(loaded.settings.microphone());
        let (hold_microphone, _) = watch::channel(loaded.settings.hold_microphone());
        let (project_vocabulary, _) = watch::channel(loaded.settings.project_vocabulary());
        let (call_alerts, _) = watch::channel(loaded.settings.call_alerts());
        let (status, _) = watch::channel(SettingsStatus {
            revision: loaded.revision.get(),
            ..Default::default()
        });
        let startup = StartupSettings::freeze(&loaded.settings);
        let effective = Arc::new(loaded.settings.clone());
        Ok(Self {
            path,
            home,
            startup,
            state: Mutex::new(State {
                loaded: Arc::new(loaded),
                note_refusals: u64::from(!effective.choices().call_note.is_on()),
                effective,
                stamp,
                recent: Vec::new(),
            }),
            aria_key,
            microphone,
            hold_microphone,
            project_vocabulary,
            call_alerts,
            status,
        })
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn snapshot(&self) -> Arc<Loaded> {
        Arc::clone(&self.lock_state().loaded)
    }

    pub(crate) fn call_note(&self) -> CallNoteSettings {
        let state = self.lock_state();
        CallNoteSettings {
            settings: Arc::clone(&state.effective),
            refusals: state.note_refusals,
        }
    }

    /// What an operation admitted now reads: restart keys stay frozen.
    pub fn effective(&self) -> Arc<CheckedSettings> {
        Arc::clone(&self.lock_state().effective)
    }

    /// The Aria key. Fires only when it changes, so the listener is not
    /// re-armed by unrelated writes.
    pub fn aria_key(&self) -> watch::Receiver<AriaKey> {
        self.aria_key.subscribe()
    }

    /// The input device to record on. Fires only when it changes.
    pub fn microphone(&self) -> watch::Receiver<Microphone> {
        self.microphone.subscribe()
    }

    /// Whether the microphone stays open between dictations. Fires only
    /// when it changes.
    pub fn hold_microphone(&self) -> watch::Receiver<bool> {
        self.hold_microphone.subscribe()
    }

    /// The folder whose project dictation uses when the app in front gives
    /// none, `None` while project vocabulary is off. Fires only when it
    /// changes.
    pub fn project_vocabulary(&self) -> watch::Receiver<Option<Directory>> {
        self.project_vocabulary.subscribe()
    }

    /// Fires only when it changes.
    pub fn call_alerts(&self) -> watch::Receiver<CallAlertSettings> {
        self.call_alerts.subscribe()
    }

    /// Fires on every change of the status: a fault, a fix, a restart key,
    /// a revert.
    pub fn status(&self) -> watch::Receiver<SettingsStatus> {
        self.status.subscribe()
    }

    /// Restart-only keys whose file value differs from the running one.
    pub(crate) fn restart_required(&self) -> Vec<String> {
        self.status.borrow().restart_required.clone()
    }

    pub fn check_patch(&self, patch: &Patch) -> Result<Written, SettingsError> {
        write::check_patch(&self.path, &self.home, patch)
    }

    /// The one write path, with the patch made from the file as it stands
    /// under the lock. The daemon's own writes pass no expected revision.
    pub fn modify<E: From<SettingsError>>(
        &self,
        expected: Option<Revision>,
        edit: impl FnOnce(&SettingsFile) -> Result<Patch, E>,
    ) -> Result<Written, E> {
        let mut keys = Vec::new();
        let written = write::modify(
            &self.path,
            &self.home,
            expected,
            |current| -> Result<Patch, E> {
                let patch = edit(current)?;
                keys = patch.keys().collect();
                Ok(patch)
            },
        )?;
        match &written {
            Written::Applied(loaded) | Written::AppliedRestartKey(loaded) => {
                self.remember(loaded, &keys)?;
            }
            // The file is valid and newer than the cache, so it is the cache.
            Written::Refused(Refusal::Conflict { current }) => {
                self.remember(current, &[])?;
            }
            Written::Refused(
                Refusal::FileInvalid(_) | Refusal::Invalid(_) | Refusal::ChangedRecently,
            ) => {}
        }
        Ok(written)
    }

    fn remember(&self, loaded: &Loaded, written: &[Key]) -> Result<(), SettingsError> {
        let effective = self.startup.apply(&loaded.settings)?;
        let mut state = self.lock_state();
        let values = loaded.settings.values();
        let now = Instant::now();
        state
            .recent
            .retain(|write| now.duration_since(write.at) < REVERT_WINDOW);
        // The last write of a key is the only one a reload can undo.
        state.recent.retain(|write| !written.contains(&write.key));
        for key in written {
            state.recent.push(RecentWrite {
                key: *key,
                value: document::value_at(&values, *key),
                at: now,
            });
        }
        if is_older(loaded.stamp, state.stamp) {
            return Ok(());
        }
        // The poll sees this stamp as already known, so a write of ours is
        // not reloaded. An edit after the write has another stamp, and is.
        state.stamp = loaded.stamp;
        self.install(&mut state, loaded.clone(), effective);
        self.publish(
            None,
            &self.startup.restart_required(&loaded.settings, &self.home),
            &[],
            loaded.revision.get(),
        );
        Ok(())
    }

    /// One check of the file. The poll thread runs this every second; tests
    /// call it directly.
    pub fn poll(&self) -> Result<Reload, SettingsError> {
        let seen = Stamp::of(&self.path)?;
        let known = self.lock_state().stamp;
        if seen == known {
            return Ok(Reload::Unchanged);
        }
        // Outside the state lock: operations keep reading while this waits.
        // A save still landing stays unseen, so the next poll takes it whole.
        let parsed = match write::settled_text(&self.path) {
            Ok(Settled::Changing) => return Ok(Reload::Unchanged),
            Ok(Settled::Text(text)) => {
                let stamp = text.as_ref().map(|text| text.stamp);
                Loaded::parse(text.as_ref().map_or("", |text| &text.raw), &self.home)
                    .map(|loaded| (loaded, stamp))
            }
            Err(error) if error.is_file_fault() => Err(error),
            Err(error) => return Err(error),
        };
        let mut state = self.lock_state();
        // A write landed during the read, so what was read may be older. The
        // next poll compares against what that write left.
        if state.stamp != known {
            return Ok(Reload::Unchanged);
        }
        // A merge that fails its check is a fault like a bad file, so the
        // edit shows instead of being skipped.
        let parsed = parsed.and_then(|(loaded, stamp)| {
            let effective = self.startup.apply(&loaded.settings)?;
            Ok((loaded, effective, stamp))
        });
        let (loaded, effective) = match parsed {
            Ok((loaded, effective, stamp)) => {
                state.stamp = stamp;
                (loaded, effective)
            }
            Err(error) => {
                state.stamp = seen;
                let restart_required = self
                    .startup
                    .restart_required(&state.loaded.settings, &self.home);
                self.publish(
                    Some(error.fault()),
                    &restart_required,
                    &[],
                    state.loaded.revision.get(),
                );
                return Ok(Reload::Invalid(error));
            }
        };
        let restart_required = self.startup.restart_required(&loaded.settings, &self.home);
        let values = loaded.settings.values();
        let now = Instant::now();
        state
            .recent
            .retain(|write| now.duration_since(write.at) < REVERT_WINDOW);
        let reverted: Vec<Key> = state
            .recent
            .iter()
            .filter(|write| document::value_at(&values, write.key) != write.value)
            .map(|write| write.key)
            .collect();
        state.recent.retain(|write| !reverted.contains(&write.key));
        let revision = loaded.revision.get();
        self.install(&mut state, loaded, effective);
        self.publish(None, &restart_required, &reverted, revision);
        Ok(Reload::Reloaded {
            restart_required,
            reverted,
        })
    }

    /// Takes a valid file as the cache. Owns every live watch sender, so a
    /// hand edit re-arms them the same way a write does.
    fn install(&self, state: &mut State, loaded: Loaded, effective: CheckedSettings) {
        if state.effective.choices().call_note.is_on() && !effective.choices().call_note.is_on() {
            state.note_refusals += 1;
        }
        state.effective = Arc::new(effective);
        send_if_changed(&self.aria_key, loaded.settings.aria_key());
        send_if_changed(&self.microphone, loaded.settings.microphone());
        send_if_changed(&self.hold_microphone, loaded.settings.hold_microphone());
        send_if_changed(&self.call_alerts, loaded.settings.call_alerts());
        send_if_changed(
            &self.project_vocabulary,
            loaded.settings.project_vocabulary(),
        );
        state.loaded = Arc::new(loaded);
    }

    fn publish(
        &self,
        fault: Option<SettingsFault>,
        restart_required: &[Key],
        reverted: &[Key],
        revision: u64,
    ) {
        let paths = |keys: &[Key]| keys.iter().map(|key| key.path().to_owned()).collect();
        send_if_changed(
            &self.status,
            SettingsStatus {
                fault,
                restart_required: paths(restart_required),
                reverted: paths(reverted),
                revision,
            },
        );
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Restart keys freeze from this read, so it must not take a prefix of a save.
fn text_at_start(path: &Path) -> Result<Option<Text>, SettingsError> {
    for _attempt in 0..START_READ_ATTEMPTS {
        if let Settled::Text(text) = write::settled_text(path)? {
            return Ok(text);
        }
    }
    Err(SettingsError::TornRead {
        path: path.to_path_buf(),
    })
}

/// A write that finished after a newer one must not replace it. Only writes
/// compare this way: a hand-restored backup can carry any older time.
fn is_older(stamp: Option<Stamp>, seen: Option<Stamp>) -> bool {
    match (stamp, seen) {
        (Some(stamp), Some(seen)) => stamp.modified < seen.modified,
        (None, Some(_)) | (Some(_), None) | (None, None) => false,
    }
}

fn send_if_changed<T: PartialEq>(sender: &watch::Sender<T>, value: T) {
    sender.send_if_modified(|seen| {
        if *seen == value {
            return false;
        }
        *seen = value;
        true
    });
}

/// Checks the file every second until dropped.
pub struct SettingsPoll {
    stop: Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SettingsPoll {
    pub fn spawn(cache: Arc<SettingsCache>) -> Result<Self, SettingsError> {
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("aria-settings-poll".to_owned())
            .spawn(move || poll_until_stopped(&cache, &stopped))
            .map_err(SettingsError::Thread)?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for SettingsPoll {
    fn drop(&mut self) {
        // A failed send means the thread has already gone, which join reports.
        self.stop.send(()).ok();
        let Some(thread) = self.thread.take() else {
            return;
        };
        if thread.join().is_err() {
            tracing::error!("the settings poll thread panicked");
        }
    }
}

fn poll_until_stopped(cache: &SettingsCache, stopped: &Receiver<()>) {
    while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(POLL_INTERVAL) {
        match cache.poll() {
            Ok(reload) => report(&reload),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "settings poll failed");
            }
        }
    }
}

/// Names the keys, never their values.
fn report(reload: &Reload) {
    match reload {
        Reload::Unchanged => {}
        Reload::Reloaded {
            restart_required,
            reverted,
        } => {
            tracing::info!("settings reloaded");
            for key in reverted {
                tracing::warn!(%key, "an editor save reverted a key the daemon wrote");
            }
            for key in restart_required {
                tracing::info!(%key, "a restart-only key changed; restart to apply");
            }
        }
        // The message can quote a value, so only the place is logged.
        Reload::Invalid(error) => match error.position() {
            Some(position) => tracing::warn!(
                line = position.line,
                column = position.column,
                "settings.toml is invalid; keeping the last good settings"
            ),
            None => tracing::warn!("settings.toml is invalid; keeping the last good settings"),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::Position;
    use super::super::document::tests::HOME;
    use super::*;

    fn store(dir: &std::path::Path, text: &str) -> SettingsCache {
        let path = dir.join("settings.toml");
        fs::write(&path, text).expect("written");
        SettingsCache::open(path, PathBuf::from(HOME)).expect("opens")
    }

    /// A hand edit that lands in the same mtime tick as the open would hide
    /// from a stat poll, so tests push the clock past it.
    fn hand_edit(store: &SettingsCache, text: &str) {
        thread::sleep(Duration::from_millis(20));
        fs::write(&store.path, text).expect("hand edit");
    }

    fn write(store: &SettingsCache, patch: &Patch) -> Written {
        store
            .modify(None, |_current| Ok::<_, SettingsError>(patch.clone()))
            .expect("writes")
    }

    fn reloaded(reload: Reload) -> (Vec<Key>, Vec<Key>) {
        match reload {
            Reload::Reloaded {
                restart_required,
                reverted,
            } => (restart_required, reverted),
            other => panic!("expected Reloaded, got {other:?}"),
        }
    }

    #[test]
    fn a_hand_edit_is_reloaded_and_re_arms_the_live_watch() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = store(dir.path(), "[memory]\nenabled = false\n");
        let mut aria_key = store.aria_key();
        let revision = store.snapshot().revision;
        assert!(matches!(store.poll().expect("polls"), Reload::Unchanged));

        hand_edit(&store, "[memory]\nenabled = true\n");
        let (restart_required, reverted) = reloaded(store.poll().expect("polls"));

        assert!(restart_required.is_empty() && reverted.is_empty());
        assert_eq!(store.snapshot().settings.memory.enabled, Some(true));
        assert_ne!(store.snapshot().revision, revision);
        assert!(
            !aria_key.has_changed().expect("alive"),
            "an unrelated edit leaves the key alone"
        );

        hand_edit(&store, "[shortcuts]\naria_key = \"fn\"\n");
        reloaded(store.poll().expect("polls"));
        assert!(aria_key.has_changed().expect("alive"));
        assert_eq!(*aria_key.borrow_and_update(), AriaKey::Fn);

        let mut microphone = store.microphone();
        hand_edit(
            &store,
            "[shortcuts]\naria_key = \"fn\"\n[dictation]\nmicrophone = \"coreaudio:usb\"\n",
        );
        reloaded(store.poll().expect("polls"));
        assert!(microphone.has_changed().expect("alive"));
        assert_eq!(microphone.borrow_and_update().as_str(), "coreaudio:usb");

        let mut hold = store.hold_microphone();
        assert!(*hold.borrow_and_update(), "held by default");
        hand_edit(
            &store,
            "[shortcuts]\naria_key = \"fn\"\n[dictation]\nmicrophone = \"coreaudio:usb\"\nhold_microphone = false\n",
        );
        reloaded(store.poll().expect("polls"));
        assert!(hold.has_changed().expect("alive"));
        assert!(!*hold.borrow_and_update());

        let mut vocabulary = store.project_vocabulary();
        hand_edit(
            &store,
            "[shortcuts]\naria_key = \"right_option\"\n[dictation.vocabulary]\nenabled = true\ndir = \"/src/writ\"\n",
        );
        reloaded(store.poll().expect("polls"));
        assert_eq!(*aria_key.borrow_and_update(), AriaKey::RightOption);
        assert!(vocabulary.has_changed().expect("alive"));
        assert_eq!(
            vocabulary
                .borrow_and_update()
                .as_ref()
                .map(Directory::as_str),
            Some("/src/writ")
        );
    }

    #[test]
    fn each_app_can_say_otherwise_about_call_alerts() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = store(dir.path(), "");
        let mut alerts = store.call_alerts();
        assert!(alerts.borrow_and_update().includes("us.zoom.xos"));

        let quiet = "[application_overrides.\"us.zoom.xos\"]\ncall_alerts = false\n";
        hand_edit(&store, quiet);
        reloaded(store.poll().expect("polls"));
        assert!(alerts.has_changed().expect("alive"));
        {
            let alerts = alerts.borrow_and_update();
            assert!(!alerts.includes("us.zoom.xos"));
            assert!(alerts.includes("com.apple.FaceTime"));
            assert!(!alerts.is_off_everywhere());
        }

        hand_edit(
            &store,
            &format!("[transcription]\ncall_alerts = false\n{quiet}"),
        );
        reloaded(store.poll().expect("polls"));
        assert!(alerts.borrow_and_update().is_off_everywhere());

        let only_zoom = "[transcription]\ncall_alerts = false\n\
            [application_overrides.\"us.zoom.xos\"]\ncall_alerts = true\n";
        hand_edit(&store, only_zoom);
        reloaded(store.poll().expect("polls"));
        let alerts = alerts.borrow_and_update();
        assert!(alerts.includes("us.zoom.xos"));
        assert!(!alerts.includes("com.apple.FaceTime"));
        assert!(!alerts.is_off_everywhere());
    }

    #[test]
    fn a_write_through_the_cache_notifies_the_aria_key_watchers() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = store(dir.path(), "");
        let mut watcher = store.aria_key();

        let mut unrelated = Patch::new();
        unrelated.set(Key::DictationOwnVoiceOnly, true);
        write(&store, &unrelated);
        assert!(!watcher.has_changed().expect("sender alive"));

        let mut key = Patch::new();
        key.set(Key::ShortcutsAriaKey, "fn");
        write(&store, &key);
        assert!(watcher.has_changed().expect("sender alive"));
        assert_eq!(*watcher.borrow_and_update(), AriaKey::Fn);
    }

    fn memory_on() -> Patch {
        let mut patch = Patch::new();
        patch.set(Key::MemoryEnabled, true);
        patch
    }

    /// An edit landing between the write's lock and its
    /// `remember` must still count as unseen.
    #[test]
    fn an_edit_right_after_a_write_is_still_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "");
        let written = write::modify::<SettingsError>(&store.path, &store.home, None, |_current| {
            Ok(memory_on())
        })
        .expect("writes");
        hand_edit(&store, "[history]\nenabled = false\n");
        let Written::Applied(loaded) = written else {
            panic!("applied");
        };

        store
            .remember(&loaded, &[Key::MemoryEnabled])
            .expect("remembers");
        reloaded(store.poll().expect("polls"));

        assert_eq!(store.effective().history.enabled, Some(false));
    }

    #[test]
    fn an_older_write_never_replaces_a_newer_cache() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "");
        let older = write::modify::<SettingsError>(&store.path, &store.home, None, |_current| {
            Ok(memory_on())
        })
        .expect("writes");
        thread::sleep(Duration::from_millis(20));
        let newer = write::modify::<SettingsError>(&store.path, &store.home, None, |_current| {
            let mut patch = Patch::new();
            patch.set(Key::HistoryEnabled, false);
            Ok(patch)
        })
        .expect("writes");
        let (Written::Applied(older), Written::Applied(newer)) = (older, newer) else {
            panic!("applied");
        };

        store.remember(&newer, &[]).expect("remembers");
        store.remember(&older, &[]).expect("remembers");

        assert_eq!(store.effective().history.enabled, Some(false));
    }

    #[test]
    fn a_restored_backup_with_an_older_time_is_still_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "[memory]\nenabled = true\n");
        hand_edit(&store, "[memory]\nenabled = false\n");
        let backup = std::time::SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&store.path)
            .unwrap()
            .set_modified(backup)
            .unwrap();

        reloaded(store.poll().expect("polls"));

        assert_eq!(store.effective().memory.enabled, Some(false));
    }

    /// Bytes that aren't text are a fault in the file, reported like any
    /// other, and later polls don't lose it.
    #[test]
    fn a_file_that_is_not_text_is_a_status_fault() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "[memory]\nenabled = true\n");
        let status = store.status();
        thread::sleep(Duration::from_millis(20));
        fs::write(&store.path, [0xff, 0xfe]).unwrap();

        assert!(matches!(store.poll().expect("polls"), Reload::Invalid(_)));

        assert!(status.borrow().fault.is_some());
        assert_eq!(store.effective().memory.enabled, Some(true));
        assert!(matches!(store.poll().expect("polls"), Reload::Unchanged));
        let refused = store
            .modify(None, |_current| Ok::<_, SettingsError>(memory_on()))
            .expect("a refusal, not an error");
        assert!(matches!(
            refused,
            Written::Refused(Refusal::FileInvalid(SettingsError::InvalidUtf8 { .. }))
        ));
    }

    /// Writing a key twice leaves one entry, so the first value
    /// doesn't read as a revert of the second.
    #[test]
    fn a_key_written_twice_is_not_reported_as_reverted() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "");
        write(&store, &memory_on());
        let mut off = Patch::new();
        off.set(Key::MemoryEnabled, false);
        write(&store, &off);

        hand_edit(&store, "# a note\n[memory]\nenabled = false\n");
        let (_restart, reverted) = reloaded(store.poll().expect("polls"));

        assert!(reverted.is_empty(), "{reverted:?}");
    }

    #[test]
    fn a_key_written_twice_then_reverted_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "");
        write(&store, &memory_on());
        let mut off = Patch::new();
        off.set(Key::MemoryEnabled, false);
        write(&store, &off);

        hand_edit(&store, "# gone\n");
        let (_restart, reverted) = reloaded(store.poll().expect("polls"));

        assert_eq!(reverted, [Key::MemoryEnabled]);
    }

    #[test]
    fn a_merge_that_fails_its_check_is_a_fault_and_keeps_the_last_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(
            dir.path(),
            "[stt]\nbackend = \"parakeet-mlx\"\ninterpreter = \"/usr/bin/python3\"\n",
        );
        // No rule joins a restart key to a live key, so only a startup
        // snapshot broken by hand can make the merge fail.
        store
            .startup
            .0
            .insert(Key::SttInterpreter, serde_json::Value::Null);

        hand_edit(
            &store,
            "[stt]\nbackend = \"parakeet-mlx\"\ninterpreter = \"/usr/bin/python3\"\n[history]\nenabled = false\n",
        );
        let reload = store.poll().expect("polls");

        assert!(
            matches!(
                reload,
                Reload::Invalid(SettingsError::Invalid {
                    key: Key::SttInterpreter,
                    ..
                })
            ),
            "{reload:?}"
        );
        assert!(store.status.borrow().fault.is_some());
        assert_eq!(store.effective().history.enabled, None);
    }

    #[test]
    fn a_restart_key_edited_live_keeps_its_startup_choice() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "[tts]\nbackend = \"kokoro\"\n");

        hand_edit(&store, "[tts]\nbackend = \"system\"\n");
        let (restart, _reverted) = reloaded(store.poll().expect("polls"));

        assert_eq!(restart, [Key::TtsBackend]);
        assert_eq!(store.effective().choices().tts, crate::TtsEngine::Kokoro);
    }

    #[test]
    fn writing_out_a_restart_keys_default_asks_for_no_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "[stt]\nbackend = \"whisper\"\n");

        hand_edit(
            &store,
            "[stt]\nbackend = \"whisper\"\n[wake]\nenabled = false\n\
             model = \"~/.aria/models/wakeword/aria.onnx\"\n[tts]\nbackend = \"system\"\n",
        );
        let (restart, _reverted) = reloaded(store.poll().expect("polls"));

        assert!(restart.is_empty(), "{restart:?}");
    }

    #[test]
    fn a_write_from_another_process_reaches_the_status_with_its_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "[memory]\nenabled = false\n");
        let mut patch = Patch::new();
        patch.set(Key::MemoryEnabled, true);

        thread::sleep(Duration::from_millis(20));
        let written = crate::write::modify(&store.path, Path::new(HOME), None, |_current| {
            Ok::<_, SettingsError>(patch)
        })
        .expect("writes");
        store.poll().unwrap();

        let Written::Applied(loaded) = written else {
            panic!("the write applies: {written:?}");
        };
        assert_eq!(store.status().borrow().revision, loaded.revision());
    }

    /// The app learns of a hand edit from this: it reads the values again
    /// when the status moves.
    #[test]
    fn a_hand_edit_of_a_live_value_moves_the_status_and_a_comment_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), "[memory]\nenabled = false\n");
        let mut status = store.status();
        let before = status.borrow_and_update().revision;

        hand_edit(&store, "[memory]\nenabled = true\n");
        store.poll().unwrap();

        assert!(status.has_changed().expect("alive"));
        let after = status.borrow_and_update().revision;
        assert_ne!(after, before);

        hand_edit(&store, "# a note\n[memory]\nenabled = true\n");
        store.poll().unwrap();

        assert!(!status.has_changed().expect("alive"));
    }

    #[test]
    fn an_invalid_edit_keeps_the_last_good_values_until_it_is_fixed() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = store(dir.path(), "[memory]\nenabled = true\n");
        let before = store.call_note().refusals;

        hand_edit(
            &store,
            "[memory]\nenabled = true\nenabld = false\n[history]\nenabled = false\n",
        );
        let reload = store.poll().expect("polls");

        assert!(matches!(reload, Reload::Invalid(_)), "{reload:?}");
        assert_eq!(store.snapshot().settings.memory.enabled, Some(true));
        assert_eq!(store.call_note().refusals, before);
        let mut status = store.status();
        let fault = status.borrow_and_update().fault.clone().expect("a fault");
        assert!(fault.message.contains("enabld"), "{}", fault.message);
        assert_eq!(fault.position, Some(Position { line: 3, column: 1 }));

        hand_edit(
            &store,
            "[memory]\nenabled = false\n[history]\nenabled = false\n",
        );
        reloaded(store.poll().expect("polls"));
        assert!(status.has_changed().expect("alive"));
        assert_eq!(status.borrow_and_update().fault, None);
        assert_eq!(store.snapshot().settings.memory.enabled, Some(false));
        assert_ne!(store.call_note().refusals, before);
    }

    #[test]
    fn a_restart_key_is_diffed_against_the_startup_snapshot() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = store(dir.path(), "[phone]\nport = 9850\n");

        hand_edit(&store, "[phone]\nport = 9999\n[tts]\nrate = 1.5\n");
        let (restart_required, _reverted) = reloaded(store.poll().expect("polls"));
        assert_eq!(restart_required, [Key::PhonePort]);
        assert_eq!(store.restart_required(), ["phone.port"]);

        hand_edit(&store, "[phone]\nport = 9850\n");
        let (restart_required, _reverted) = reloaded(store.poll().expect("polls"));
        assert!(
            restart_required.is_empty(),
            "back to the startup value needs no restart"
        );
    }

    #[test]
    fn a_stores_own_write_is_not_reloaded_and_a_revert_of_it_is_named() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = store(dir.path(), "[memory]\nenabled = false\n");
        let mut patch = Patch::new();
        patch.set(Key::MemoryEnabled, true);

        assert!(matches!(write(&store, &patch), Written::Applied(_)));
        assert!(matches!(store.poll().expect("polls"), Reload::Unchanged));
        assert_eq!(store.snapshot().settings.memory.enabled, Some(true));

        hand_edit(&store, "[memory]\nenabled = false\n");
        let (_restart_required, reverted) = reloaded(store.poll().expect("polls"));
        assert_eq!(reverted, [Key::MemoryEnabled]);
        assert_eq!(store.status().borrow().reverted, ["memory.enabled"]);

        hand_edit(&store, "[memory]\nenabled = true\n");
        let (_restart_required, reverted) = reloaded(store.poll().expect("polls"));
        assert!(reverted.is_empty(), "a revert is reported once");
        assert!(store.status().borrow().reverted.is_empty());
    }

    #[test]
    fn dropping_the_poll_joins_its_thread_at_once() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = Arc::new(store(dir.path(), ""));
        let poll = SettingsPoll::spawn(Arc::clone(&store)).expect("spawns");

        let dropped_at = Instant::now();
        drop(poll);

        assert!(dropped_at.elapsed() < POLL_INTERVAL);
        assert_eq!(
            Arc::strong_count(&store),
            1,
            "the thread let go of the store"
        );
    }

    #[test]
    fn a_panic_under_the_state_lock_does_not_stop_later_reads() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = store(dir.path(), "[memory]\nenabled = true\n");

        thread::scope(|scope| {
            let holder = scope.spawn(|| {
                let _state = store.lock_state();
                panic!("poisons the lock");
            });
            assert!(holder.join().is_err());
        });

        assert_eq!(store.effective().memory.enabled, Some(true));
    }
}
