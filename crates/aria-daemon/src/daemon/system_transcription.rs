//! Daemon ownership of the system transcription.
//!
//! A mutexed slot rather than an actor: a system transcription must outlive the
//! RPC that started it, so nothing here ties cancellation to a request.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use aria_kit::cancel::CancelToken;

use aria_kit::audio::{RecordingReader, Stopper};
use aria_primitives::error_chain;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_voice::config::{SpeakerConfig, SystemTranscriptionConfig};
use aria_voice::history::TRANSCRIPTION_INTERRUPTED;
use aria_voice::system_transcription::unsaved::{
    UnsavedFolder, UnsavedText, UnsavedTranscriptList,
};
use aria_voice::system_transcription::{
    Ended, Kept, SaveHistory, SpeakerModel, StopReason, SystemAudioCapture,
    SystemTranscriptionError, SystemTranscriptionEventEmitter, SystemTranscriptionSnapshot,
    SystemTranscriptionStage, SystemTranscriptionStarted, SystemTranscriptionStopped,
    TranscriptFile, TranscriptFolders, TranscriptSaving, run_session,
};

use super::history::HistoryStore;
use super::host::DaemonLifetime;

pub(super) struct SystemTranscriptionState {
    lifetime: DaemonLifetime,
    home: PathBuf,
    cache: Arc<aria_settings::SettingsCache>,
    settings: Arc<aria_settings::SettingsStore>,
    events: SystemTranscriptionEventEmitter,
    vocabulary: Arc<aria_indexer::Runtime>,
    history: Arc<HistoryStore>,
    active: Mutex<Slot>,
    /// Taken before `active` and held while the unsaved folder removes files,
    /// and by Start while it makes a session's file. So a listing never
    /// removes a file a session is about to write.
    files: Mutex<()>,
}

enum Slot {
    Idle,
    Running(ActiveSystemTranscription),
    /// The session ended on its own after Start had answered.
    Ended {
        ending: Ending,
        speaker_model: SpeakerModel,
    },
}

#[derive(Clone)]
struct Ending {
    outcome: Result<StopReason, RpcFailure>,
    /// `None` when it kept no file.
    transcript: Option<PathBuf>,
}

struct ActiveSystemTranscription {
    stopper: Stopper,
    /// Checked around a model load, so a stop during the load ends the
    /// session once it returns instead of starting transcription.
    cancel: CancelToken,
    thread: JoinHandle<()>,
    /// Published before the session announces its end, so no status read
    /// after that finds it running while its thread winds down.
    ending: Arc<OnceLock<Ending>>,
    transcript: PathBuf,
    saving: TranscriptSaving,
    speaker_model: SpeakerModel,
}

impl SystemTranscriptionState {
    pub(super) fn new(
        lifetime: DaemonLifetime,
        home: PathBuf,
        cache: Arc<aria_settings::SettingsCache>,
        settings: Arc<aria_settings::SettingsStore>,
        events: SystemTranscriptionEventEmitter,
        vocabulary: Arc<aria_indexer::Runtime>,
        history: Arc<HistoryStore>,
    ) -> Self {
        // No session runs yet, so any staging file is a crash's.
        TranscriptFolders::at(&home).remove_staging();
        Self {
            lifetime,
            home,
            cache,
            settings,
            events,
            vocabulary,
            history,
            active: Mutex::new(Slot::Idle),
            files: Mutex::new(()),
        }
    }

    /// Accepts a session; capture and model initialization run on worker threads.
    /// `output` is an exact file for this session, in place of one in Aria's
    /// folders.
    pub(super) fn start(
        &self,
        output: Option<PathBuf>,
    ) -> Result<SystemTranscriptionStarted, RpcFailure> {
        if self.lifetime == DaemonLifetime::OnDemand {
            return Err(RpcFailure::new(
                RpcErrorCode::Unsupported,
                "transcription needs the persistent aria daemon; start `aria daemon`",
            ));
        }
        let _files = self.lock_files();
        let mut slot = self.lock();
        harvest(&mut slot);
        match &*slot {
            Slot::Running(active) => {
                return Ok(SystemTranscriptionStarted {
                    already_running: true,
                    transcript: active.transcript.clone(),
                    saving: active.saving,
                    speaker_model: active.speaker_model,
                });
            }
            Slot::Idle | Slot::Ended { .. } => {}
        }
        // `files` keeps another Start out until this one fills the slot.
        drop(slot);

        let internal = |error: aria_settings::config::ConfigError| {
            RpcFailure::new(RpcErrorCode::Internal, error_chain(&error))
        };
        let settings = self.cache.effective();
        let mut config =
            SystemTranscriptionConfig::load(&settings, &self.home).map_err(internal)?;
        config.engine =
            aria_voice::stt::resolve_system_transcription_fallback(config.engine, &self.home);
        let speaker = SpeakerConfig::load(&settings.speaker, &self.home);
        // Checked once here, so the reply, status, and Started all agree.
        let speaker_model = SpeakerModel::check(&speaker);
        // An unreadable settings file refuses the session rather than guess whether to save
        // history.
        let save = if self
            .settings
            .snapshot()
            .map_err(|error| RpcFailure::from(&error))?
            .settings
            .history_enabled
        {
            SaveHistory::On
        } else {
            SaveHistory::Off
        };
        let (sink, kept) = open_transcript(&self.home, &self.history, output, save)?;
        let (transcript, saving) = (kept.path.clone(), kept.saving);
        let cancel = CancelToken::new();
        // System transcription has no focused project, so it uses personal words only.
        let vocabulary = self.vocabulary.personal();
        // The worker runs only a session Start sends it. A spawn that fails
        // drops the kept transcript, which ends it as interrupted.
        let (send, received) = mpsc::sync_channel::<Session>(1);
        let ending = Arc::new(OnceLock::new());
        let thread = thread::Builder::new()
            .name("aria-transcribe".into())
            .spawn({
                let events = self.events.clone();
                let cancel = cancel.clone();
                let ending = Arc::clone(&ending);
                move || {
                    // Start ended without sending one, so no session begins.
                    let Ok(session) = received.recv() else {
                        return;
                    };
                    let result = run_session(
                        &config,
                        &speaker,
                        speaker_model,
                        &vocabulary,
                        &events,
                        session.capture,
                        session.recording,
                        session.sink,
                        &cancel,
                    );
                    finish(result, session.kept, &ending, &events);
                }
            })
            .map_err(|error| RpcFailure::new(RpcErrorCode::Internal, error_chain(&error)))?;
        // Capture starts only while `active` is held and fills the slot
        // before release, so a Stop never finds it running unseen.
        let mut slot = self.lock();
        debug_assert!(
            !matches!(*slot, Slot::Running(_)),
            "`files` keeps another Start out"
        );
        let (capture, recording) = match SystemAudioCapture::spawn() {
            Ok(spawned) => spawned,
            Err(error) => {
                drop(slot);
                drop(send);
                // The worker had nothing to run, so it has ended.
                let _ = thread.join();
                let failure = RpcFailure::from(&error);
                drop(sink);
                kept.finish(Some(failure.clone()));
                return Err(failure);
            }
        };
        *slot = Slot::Running(ActiveSystemTranscription {
            stopper: capture.stopper(),
            cancel,
            thread,
            ending,
            transcript: transcript.clone(),
            saving,
            speaker_model,
        });
        // A worker that already ended drops the session, which stops its
        // capture.
        let _ = send.send(Session {
            capture,
            recording,
            sink,
            kept,
        });
        drop(slot);
        tracing::info!(transcript = %transcript.display(), "system transcription started");
        Ok(SystemTranscriptionStarted {
            already_running: false,
            transcript,
            saving,
            speaker_model,
        })
    }

    /// Stops the running session, reporting a session that failed instead of
    /// stopping cleanly as that failure.
    pub(super) fn stop(&self) -> Result<SystemTranscriptionStopped, RpcFailure> {
        // The lock is held through the join so a concurrent Start cannot
        // open a second capture while this one winds down.
        stop(&mut self.lock())
    }

    pub(super) fn status(&self) -> SystemTranscriptionSnapshot {
        let mut slot = self.lock();
        harvest(&mut slot);
        match &*slot {
            Slot::Idle => SystemTranscriptionSnapshot {
                running: false,
                transcript: PathBuf::new(),
                speaker_model: SpeakerModel::Installed,
                ended: None,
            },
            Slot::Running(active) => SystemTranscriptionSnapshot {
                running: true,
                transcript: active.transcript.clone(),
                speaker_model: active.speaker_model,
                ended: None,
            },
            Slot::Ended {
                ending,
                speaker_model,
            } => SystemTranscriptionSnapshot {
                running: false,
                transcript: ending.transcript.clone().unwrap_or_default(),
                speaker_model: *speaker_model,
                ended: Some(match &ending.outcome {
                    Ok(reason) => Ended::Stopped(*reason),
                    Err(failure) => Ended::Failed(failure.clone()),
                }),
            },
        }
    }

    /// The unsaved transcripts but the running session's.
    pub(super) fn unsaved(&self) -> Result<UnsavedTranscriptList, RpcFailure> {
        let _files = self.lock_files();
        let running = self.running();
        self.unsaved_folder()?
            .list(running.as_deref())
            .map_err(|error| RpcFailure::from(&error))
    }

    pub(super) fn read_unsaved(&self, name: &str) -> Result<UnsavedText, RpcFailure> {
        self.unsaved_folder()?
            .get(name)
            .and_then(|transcript| transcript.read())
            .map_err(|error| RpcFailure::from(&error))
    }

    pub(super) fn discard_unsaved(&self, name: &str) -> Result<(), RpcFailure> {
        let _files = self.lock_files();
        let running = self.running();
        self.unsaved_folder()?
            .discard(name, running.as_deref())
            .map_err(|error| RpcFailure::from(&error))
    }

    /// Opens `name` to read, for a copy the caller writes at `destination`.
    pub(super) fn export_unsaved(
        &self,
        name: &str,
        destination: &Path,
    ) -> Result<File, RpcFailure> {
        let _files = self.lock_files();
        let running = self.running();
        self.unsaved_folder()?
            .open_to_export(name, destination, running.as_deref())
            .map_err(|error| RpcFailure::from(&error))
    }

    fn unsaved_folder(&self) -> Result<UnsavedFolder, RpcFailure> {
        self.history
            .with_optional_store(|store| UnsavedFolder::open(&self.home, store))
            .map_err(|error| RpcFailure::from(&error))
    }

    fn running(&self) -> Option<PathBuf> {
        let mut slot = self.lock();
        harvest(&mut slot);
        running(&slot).map(Path::to_path_buf)
    }

    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_files(&self) -> MutexGuard<'_, ()> {
        self.files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Daemon shutdown ends capture and preserves the transcript tail.
impl Drop for SystemTranscriptionState {
    fn drop(&mut self) {
        let previous = std::mem::replace(&mut *self.lock(), Slot::Idle);
        if let Slot::Running(active) = previous
            && let Err(failure) = join(active).outcome
        {
            tracing::warn!(
                code = failure.code.label(),
                message = failure.message,
                "system transcription failed during daemon shutdown"
            );
        }
    }
}

/// What the worker runs, sent once the slot holds the capture's stopper.
struct Session {
    capture: SystemAudioCapture,
    recording: RecordingReader,
    sink: TranscriptFile,
    kept: KeptTranscript,
}

/// Opens the session's file. Its entry, if any, ends through `history`.
fn open_transcript(
    home: &Path,
    history: &Arc<HistoryStore>,
    output: Option<PathBuf>,
    save: SaveHistory,
) -> Result<(TranscriptFile, KeptTranscript), RpcFailure> {
    let (sink, kept) = history
        .write_optional_store(
            |store| TranscriptFolders::at(home).start(output, store, save),
            |(_, kept)| kept.saving() == TranscriptSaving::History,
            |error| match error {
                aria_voice::system_transcription::StartError::History(error) => Some(error),
                _ => None,
            },
        )
        .map_err(|error| RpcFailure::from(&error))?;
    Ok((sink, KeptTranscript::new(kept, Arc::clone(history))))
}

/// A session's file and what keeps it. It ends exactly once: with the
/// session's outcome, or, dropped without one, as interrupted.
struct KeptTranscript {
    path: PathBuf,
    saving: TranscriptSaving,
    history: Arc<HistoryStore>,
    started: Instant,
    /// Taken when it ends.
    kept: Option<Kept>,
}

impl KeptTranscript {
    fn new(kept: Kept, history: Arc<HistoryStore>) -> Self {
        Self {
            path: kept.path().to_path_buf(),
            saving: kept.saving(),
            history,
            started: Instant::now(),
            kept: Some(kept),
        }
    }

    /// `None` when the session kept no file.
    fn finish(mut self, failure: Option<RpcFailure>) -> Option<PathBuf> {
        self.end(failure)
    }

    fn end(&mut self, failure: Option<RpcFailure>) -> Option<PathBuf> {
        let stays = match self.kept.take()? {
            Kept::History { id, .. } => self.history.finish_transcript(
                id,
                self.started.elapsed().as_millis() as u64,
                failure,
            ),
            Kept::HistoryOff(session) | Kept::HistoryFull(session) => match session.finish() {
                Ok(kept) => kept.is_some(),
                Err(error) => {
                    tracing::warn!(error = %error_chain(&error), "a blank unsaved transcript could not be removed");
                    true
                }
            },
            Kept::Output(_) => true,
        };
        stays.then(|| self.path.clone())
    }
}

impl Drop for KeptTranscript {
    fn drop(&mut self) {
        self.end(Some(RpcFailure::new(
            RpcErrorCode::Internal,
            TRANSCRIPTION_INTERRUPTED,
        )));
    }
}

/// Saves the session and marks it ended before announcing its end, so whoever reacts to the
/// last stage finds it in history and no longer running.
fn finish(
    result: Result<StopReason, SystemTranscriptionError>,
    kept: KeptTranscript,
    ending: &OnceLock<Ending>,
    events: &SystemTranscriptionEventEmitter,
) {
    let outcome = result.map_err(|error| RpcFailure::from(&error));
    let transcript = kept.finish(outcome.as_ref().err().cloned());
    let shown = transcript.as_deref().map(Arc::from);
    let stage = match &outcome {
        Ok(reason) => SystemTranscriptionStage::Stopped {
            reason: *reason,
            transcript: shown,
        },
        Err(failure) => SystemTranscriptionStage::Failed {
            code: failure.code,
            transcript: shown,
        },
    };
    let _ = ending.set(Ending {
        outcome,
        transcript,
    });
    events.emit(stage);
}

fn running(slot: &Slot) -> Option<&Path> {
    match slot {
        Slot::Running(active) => Some(&active.transcript),
        Slot::Idle | Slot::Ended { .. } => None,
    }
}

fn stop(slot: &mut Slot) -> Result<SystemTranscriptionStopped, RpcFailure> {
    harvest(slot);
    match std::mem::replace(slot, Slot::Idle) {
        Slot::Idle => Ok(SystemTranscriptionStopped {
            was_running: false,
            transcript: PathBuf::new(),
        }),
        Slot::Ended { ending, .. } => Ok(SystemTranscriptionStopped {
            was_running: false,
            transcript: ending.transcript.unwrap_or_default(),
        }),
        Slot::Running(active) => {
            let ending = join(active);
            let reason = ending.outcome?;
            tracing::info!(transcript = ?ending.transcript, "system transcription stopped");
            Ok(SystemTranscriptionStopped {
                // A session that stopped itself before this stop reached it
                // was not running.
                was_running: reason == StopReason::Asked,
                transcript: ending.transcript.unwrap_or_default(),
            })
        }
    }
}

/// Moves a session that ended on its own into the reportable `Ended` state.
fn harvest(slot: &mut Slot) {
    let Slot::Running(active) = &*slot else {
        return;
    };
    // A worker that finished without publishing an ending panicked.
    if active.ending.get().is_none() && !active.thread.is_finished() {
        return;
    }
    let Slot::Running(active) = std::mem::replace(slot, Slot::Idle) else {
        unreachable!("the slot was just observed running");
    };
    let speaker_model = active.speaker_model;
    let ending = join(active);
    if let Err(failure) = &ending.outcome {
        tracing::warn!(
            code = failure.code.label(),
            message = failure.message,
            "system transcription ended with an error"
        );
    }
    *slot = Slot::Ended {
        ending,
        speaker_model,
    };
}

fn join(active: ActiveSystemTranscription) -> Ending {
    active.cancel.cancel();
    active.stopper.stop();
    let _ = active.thread.join();
    active.ending.get().cloned().unwrap_or_else(|| Ending {
        outcome: Err(RpcFailure::new(
            RpcErrorCode::Internal,
            "the transcription thread panicked",
        )),
        transcript: Some(active.transcript),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aria_voice::history::HistoryQuery;
    use aria_voice::system_transcription::SystemTranscriptionEvent;

    fn history(directory: &Path) -> Arc<HistoryStore> {
        Arc::new(HistoryStore::open(
            &directory.join("history"),
            Arc::new(crate::daemon::storage::StorageKey::for_tests()),
        ))
    }

    fn listed(history: &HistoryStore) -> Vec<aria_voice::history::HistoryEntry> {
        history
            .list(HistoryQuery {
                section: None,
                query: String::new(),
                before_id: None,
                limit: 10,
                collapse_chats: false,
            })
            .expect("history lists")
            .entries
    }

    /// A running slot whose worker publishes it ended for `reason`, then
    /// exits once `release` fires.
    fn running(reason: StopReason, release: mpsc::Receiver<()>) -> Slot {
        let ending = Arc::new(OnceLock::new());
        let thread = thread::spawn({
            let ending = Arc::clone(&ending);
            move || {
                let _ = ending.set(Ending {
                    outcome: Ok(reason),
                    transcript: None,
                });
                let _ = release.recv();
            }
        });
        Slot::Running(ActiveSystemTranscription {
            stopper: Stopper::new(),
            cancel: CancelToken::new(),
            thread,
            ending,
            transcript: PathBuf::from("/tmp/transcript.txt"),
            saving: TranscriptSaving::History,
            speaker_model: SpeakerModel::Installed,
        })
    }

    #[test]
    fn a_session_that_announced_its_end_no_longer_reads_running() {
        let (release, released) = mpsc::channel();
        let mut slot = running(StopReason::AutoStop, released);
        let Slot::Running(active) = &slot else {
            unreachable!()
        };
        while active.ending.get().is_none() {
            thread::yield_now();
        }
        let releasing = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(100));
            release.send(())
        });

        harvest(&mut slot);

        assert!(matches!(
            slot,
            Slot::Ended {
                ending: Ending {
                    outcome: Ok(StopReason::AutoStop),
                    ..
                },
                ..
            }
        ));
        releasing.join().unwrap().unwrap();
    }

    #[test]
    fn a_stop_after_the_session_stopped_itself_stopped_nothing() {
        let (release, released) = mpsc::channel();
        release.send(()).unwrap();
        let mut slot = running(StopReason::AutoStop, released);

        let stopped = stop(&mut slot).expect("the session ended cleanly");

        assert!(!stopped.was_running);
    }

    #[test]
    fn a_session_is_in_history_before_its_end_is_announced() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let history = history(directory.path());
        let (_sink, kept) = open_transcript(directory.path(), &history, None, SaveHistory::On)
            .expect("the session opens");
        std::fs::write(&kept.path, "Standup notes.").expect("the transcript is written");
        let listed_at_stop = Arc::new(Mutex::new(None));
        let events = SystemTranscriptionEventEmitter::forwarded_by({
            let history = Arc::clone(&history);
            let listed_at_stop = Arc::clone(&listed_at_stop);
            move |event| {
                if matches!(
                    event,
                    SystemTranscriptionEvent::Stage(SystemTranscriptionStage::Stopped { .. })
                ) {
                    let excerpts = listed(&history)
                        .into_iter()
                        .map(|entry| entry.text)
                        .collect::<Vec<_>>();
                    *listed_at_stop.lock().unwrap() = Some(excerpts);
                }
            }
        });

        finish(Ok(StopReason::Asked), kept, &OnceLock::new(), &events);

        assert_eq!(
            *listed_at_stop.lock().unwrap(),
            Some(vec!["Standup notes.".to_owned()])
        );
    }

    #[test]
    fn a_session_that_heard_nothing_ends_naming_no_file() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let history = history(directory.path());
        let (sink, kept) = open_transcript(directory.path(), &history, None, SaveHistory::On)
            .expect("the session opens");
        drop(sink);
        let path = kept.path.clone();
        let announced = Arc::new(Mutex::new(None));
        let events = SystemTranscriptionEventEmitter::forwarded_by({
            let announced = Arc::clone(&announced);
            move |event| {
                if let SystemTranscriptionEvent::Stage(SystemTranscriptionStage::Stopped {
                    transcript,
                    ..
                }) = event
                {
                    *announced.lock().unwrap() = Some(transcript);
                }
            }
        });
        let ending = OnceLock::new();

        finish(Ok(StopReason::AutoStop), kept, &ending, &events);

        assert!(!path.exists());
        assert_eq!(*announced.lock().unwrap(), Some(None));
        assert_eq!(
            ending.get().and_then(|ending| ending.transcript.clone()),
            None
        );
    }

    #[test]
    fn a_session_that_ends_without_an_outcome_ends_its_entry_as_interrupted() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let history = history(directory.path());
        let (sink, kept) = open_transcript(directory.path(), &history, None, SaveHistory::On)
            .expect("the session opens");
        std::fs::write(&kept.path, "Standup notes.").expect("the transcript is written");

        drop(sink);
        drop(kept);

        let entries = listed(&history);
        assert!(matches!(
            &entries[..],
            [entry] if entry.duration_ms.is_some()
                && entry.error.as_ref().is_some_and(|error| error.message == TRANSCRIPTION_INTERRUPTED)
        ));
    }

    #[test]
    fn a_session_run_while_history_is_unavailable_is_listed_but_kept_from_discard() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let (sink, kept) = open_transcript(
            directory.path(),
            &Arc::new(HistoryStore::new()),
            None,
            SaveHistory::Off,
        )
        .expect("the session opens");
        std::fs::write(&kept.path, "[00:00:01] heard").expect("the transcript is written");
        drop(sink);
        let name = kept.path.file_name().unwrap().to_str().unwrap().to_owned();
        let path = kept.path.clone();
        finish(
            Ok(StopReason::Asked),
            kept,
            &OnceLock::new(),
            &SystemTranscriptionEventEmitter::forwarded_by(|_| {}),
        );

        let folder = UnsavedFolder::open(directory.path(), None).expect("the unsaved folder");
        let listed = folder.list(None).expect("the unsaved transcripts list");
        let discarded = folder.discard(&name, None);

        assert_eq!(
            listed
                .transcripts
                .iter()
                .map(|transcript| transcript.name())
                .collect::<Vec<_>>(),
            [name.as_str()]
        );
        assert!(
            matches!(discarded, Err(error) if RpcErrorCode::from(&error) == RpcErrorCode::HistoryUnavailable)
        );
        assert!(path.exists());
    }
}
