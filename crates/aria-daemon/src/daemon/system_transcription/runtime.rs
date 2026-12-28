//! Daemon ownership of the system transcription.
//!
//! A mutexed slot rather than an actor: a system transcription must outlive the
//! RPC that started it, so nothing here ties cancellation to a request.

use std::collections::HashSet;
use std::fs::File;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use aria_kit::audio::{RecordingReader, Stopper};
use aria_kit::cancel::CancelToken;
use aria_platform::app_audio::{self, Changes};
use aria_platform::{call_site, power};
use aria_primitives::error_chain;
use aria_settings::Settings;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_voice::config::{SpeakerConfig, SystemTranscriptionConfig};
use aria_voice::history::TRANSCRIPTION_INTERRUPTED;
use aria_voice::microphone::Gate;
use aria_voice::stats::Usage;
use aria_voice::system_transcription::sessions::{
    self, AudioSaving, Decoder, Explanation, ExplanationError, RecordedSession, SavedSession,
    SavingWatch, SessionEnd, SessionError, SessionId, SessionTranscript, SessionsFolder, YourAudio,
    is_low_on_space,
};
use aria_voice::system_transcription::unsaved::{
    CopiedText, UnsavedFolder, UnsavedText, UnsavedTranscriptList,
};
use aria_voice::system_transcription::{
    Answer, Answered, AudioGate, CaptureEnd, Ended, Erased, FlowError, Kept, RecordedLength,
    ReservedAudio, SaveHistory, SessionFlow, SessionLanguage, Side, SideLevel, SpeakerModel,
    StopReason, SystemAudioCapture, SystemTranscriptionError, SystemTranscriptionSnapshot,
    SystemTranscriptionStage, SystemTranscriptionStarted, SystemTranscriptionStopped, TextOnly,
    Transcribed, TranscriptFile, TranscriptFolders, TranscriptSaving, Wrote, YourRecording,
    YourSideCapture, YourSideEraser, YourSideEvents, YourSideFeed, is_same_path, run_session,
};

use super::super::history::HistoryStore;
use super::super::host::DaemonLifetime;
use super::super::microphone::input;
use super::super::records::Records;
use super::super::stats::StatsRecorder;
use super::alerts::{self, CallAlerts};
use super::events::{SessionEventEmitter, SessionEvents};
use super::final_pass;
use super::flow::{CallWatch, FlowControl};
use super::notes::CallNotes;
use super::sessions::Sessions;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecordingNotice {
    /// The version of the explanation the client just showed.
    Explained(u32),
    /// A person started the session, and counts on the explanation they saw
    /// before.
    SeenBefore,
    /// The client shows the recording for as long as it runs.
    OnScreen,
    /// Nobody said that a person knows.
    Missing,
}

pub(crate) struct UnsavedListing {
    pub(crate) unsaved: UnsavedTranscriptList,
    /// `None` while they can't be read.
    pub(crate) sessions: Option<Vec<SavedSession>>,
    pub(crate) editable: HashSet<String>,
    pub(crate) said: HashSet<PathBuf>,
}

const MAX_DRAINING: usize = 2;
const MAX_CALL_WATCHES: usize = 2;

pub(in crate::daemon) struct SystemTranscriptionState {
    lifetime: DaemonLifetime,
    home: PathBuf,
    cache: Arc<aria_settings::SettingsCache>,
    settings: Arc<aria_settings::SettingsStore>,
    events: SessionEventEmitter,
    vocabulary: Arc<aria_indexer::Runtime>,
    history: Arc<HistoryStore>,
    stats: StatsRecorder,
    sessions: Arc<Sessions>,
    notes: Arc<CallNotes>,
    explanation: Explanation,
    active: Mutex<Active>,
    /// Taken before `active` and held while the unsaved folder removes files,
    /// and by Start while it makes a session's file. So a listing never
    /// removes a file a session is about to write.
    files: Mutex<()>,
    finishing: Mutex<Option<JoinHandle<()>>>,
    microphone: Arc<Gate>,
    reserved: ReservedAudio,
    passes: Arc<final_pass::Wake>,
    passing: Mutex<Option<JoinHandle<()>>>,
    alerts: Arc<CallAlerts>,
    alerting: Mutex<Option<JoinHandle<()>>>,
}

struct Active {
    slot: Slot,
    draining: Vec<Draining>,
    watches: Vec<CallWatch>,
}

struct Draining {
    transcript: PathBuf,
    capture_end: CaptureEnd,
    cancel: CancelToken,
    ending: Arc<OnceLock<Ending>>,
    thread: Option<JoinHandle<()>>,
}

impl From<ActiveSystemTranscription> for Draining {
    fn from(session: ActiveSystemTranscription) -> Self {
        Self {
            transcript: session.transcript,
            capture_end: session.capture_end,
            cancel: session.cancel,
            ending: session.ending,
            thread: Some(session.thread),
        }
    }
}

impl Active {
    fn harvest(&mut self) {
        let Slot::Running(session) = &self.slot else {
            return;
        };
        let Some(ending) = session.ending.get() else {
            return;
        };
        if let Err(failure) = &ending.outcome {
            tracing::warn!(
                code = failure.code.label(),
                message = failure.message,
                "system transcription ended with an error"
            );
        }
        let ended = Slot::Ended {
            ending: ending.clone(),
            speaker_model: session.speaker_model,
        };
        if let Slot::Running(session) = std::mem::replace(&mut self.slot, ended) {
            self.draining.push(session.into());
        }
    }

    fn make_way(&mut self) {
        self.slot = match std::mem::replace(&mut self.slot, Slot::Idle) {
            Slot::Running(session) if session.capture_end.has_come() => {
                self.draining.push(session.into());
                Slot::Idle
            }
            slot => slot,
        };
        self.draining.retain(|session| match &session.thread {
            Some(thread) => !thread.is_finished(),
            None => session.ending.get().is_none(),
        });
        self.watches.retain(|watch| !watch.is_finished());
    }

    fn take_workers(&mut self) -> Vec<JoinHandle<()>> {
        // A listing already in flight must still see every unfinished file.
        self.draining
            .iter_mut()
            .filter_map(|session| session.thread.take())
            .collect()
    }

    fn closing_capture(&self) -> Option<&CaptureEnd> {
        let end = &self.draining.last()?.capture_end;
        (!end.has_come()).then_some(end)
    }

    fn writing(&self) -> impl Iterator<Item = &PathBuf> {
        let running = match &self.slot {
            Slot::Running(active) => Some(&active.transcript),
            Slot::Idle | Slot::Ended { .. } => None,
        };
        let draining = self
            .draining
            .iter()
            .filter(|session| session.ending.get().is_none())
            .map(|session| &session.transcript);
        running.into_iter().chain(draining)
    }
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
    capture_end: CaptureEnd,
    /// Gives up on a model still loading. Only a quitting daemon cancels it,
    /// since a stop still wants the words said meanwhile.
    cancel: CancelToken,
    thread: JoinHandle<()>,
    /// Published before the session announces its end, so no status read
    /// after that finds it running while its thread winds down.
    ending: Arc<OnceLock<Ending>>,
    transcript: PathBuf,
    saving: TranscriptSaving,
    speaker_model: SpeakerModel,
    language: SessionLanguage,
    audio: Result<Option<SavingWatch>, TextOnly>,
    flow: FlowControl,
    /// `None` when it can't record the microphone.
    eraser: Option<YourSideEraser>,
    length: RecordedLength,
    /// `None` when it saves no audio.
    your_audio: Option<YourAudio>,
    erased: Option<Erased>,
}

struct Beginning {
    decoder: Decoder,
    language: SessionLanguage,
    sink: TranscriptFile,
    kept: KeptTranscript,
    text_only: Option<TextOnly>,
    flow: SessionFlow,
}

struct Live {
    capture_end: CaptureEnd,
    length: RecordedLength,
    eraser: Option<YourSideEraser>,
    audio: Option<YourAudio>,
    erased: Option<Erased>,
}

impl Live {
    fn erase(&self, so_far: Range<u64>) {
        if let Some(audio) = &self.audio {
            audio.erase(so_far.clone());
        }
        if let Some(erased) = &self.erased {
            erased.push(so_far);
        }
        if let Some(eraser) = &self.eraser {
            eraser.erase();
        }
    }
}

impl SystemTranscriptionState {
    #[allow(
        clippy::too_many_arguments,
        reason = "assembly hands over each part of the daemon a session uses"
    )]
    pub(in crate::daemon) fn spawn(
        lifetime: DaemonLifetime,
        home: PathBuf,
        cache: Arc<aria_settings::SettingsCache>,
        settings: Arc<aria_settings::SettingsStore>,
        events: SessionEventEmitter,
        vocabulary: Arc<aria_indexer::Runtime>,
        records: Records,
        sessions: Arc<Sessions>,
        microphone: Arc<Gate>,
        reserved: ReservedAudio,
    ) -> Arc<Self> {
        // No session runs yet, so any staging file is a crash's.
        TranscriptFolders::at(&home).remove_staging();
        SessionsFolder::remove_leftovers(&home);
        let changes = Changes::new();
        let alerts = CallAlerts::new(cache.call_alerts(), changes.waker(), events.clone());
        let notes = CallNotes::new(Arc::clone(&sessions), Arc::clone(&settings));
        let state = Arc::new(Self {
            lifetime,
            explanation: Explanation::at(&home),
            home,
            cache,
            settings,
            events,
            vocabulary,
            history: records.history,
            stats: records.stats,
            sessions,
            notes,
            active: Mutex::new(Active {
                slot: Slot::Idle,
                draining: Vec::new(),
                watches: Vec::new(),
            }),
            files: Mutex::new(()),
            finishing: Mutex::new(None),
            microphone,
            reserved,
            passes: Arc::default(),
            passing: Mutex::new(None),
            alerts: Arc::new(alerts),
            alerting: Mutex::new(None),
        });
        // One request can outlive an on-demand daemon's life, and a pass
        // would keep it from ending.
        if lifetime == DaemonLifetime::Persistent {
            let spawned = final_pass::spawn(Arc::downgrade(&state), Arc::clone(&state.passes));
            match spawned {
                Ok(thread) => *state.lock_passing() = Some(thread),
                Err(error) => {
                    tracing::error!(error = %error_chain(&error), "no transcript will get its final pass");
                }
            }
            if app_audio::is_supported() {
                match alerts::spawn(Arc::clone(&state.alerts), changes) {
                    Ok(thread) => *state.lock_alerting() = Some(thread),
                    Err(error) => {
                        state.alerts.stop();
                        tracing::error!(error = %error_chain(&error), "no call will be noticed");
                    }
                }
            } else {
                state.alerts.stop();
            }
        }
        state
    }

    /// Returns `false` when no pass waits, none can run yet, or other work
    /// called it off.
    pub(super) fn improve_next(
        &self,
        proceed: impl FnMut(&CancelToken) -> bool,
    ) -> Result<bool, SessionError> {
        let Ok((folder, history)) = self.sessions.with_history() else {
            return Ok(false);
        };
        let Some(session_id) = folder.waiting()? else {
            return Ok(false);
        };
        let Ok(decoder) = self.decoder() else {
            return Ok(false);
        };
        let save = self.sessions.save_history();
        let improved = folder.improve(&session_id, &decoder, &history, save, proceed);
        self.sessions.observe(improved)
    }

    /// Whether a session records, writes its last words, or is being
    /// finished.
    pub(super) fn is_taken(&self) -> bool {
        let writing = {
            let mut active = self.lock();
            active.harvest();
            active.writing().next().is_some()
        };
        writing || self.sessions.folder().is_ok_and(|folder| folder.is_taken())
    }

    pub(super) fn is_dictating(&self) -> bool {
        self.microphone.is_held()
    }

    /// The app whose call a running session follows.
    pub(in crate::daemon) fn call(&self) -> Option<app_audio::App> {
        match &self.lock().slot {
            Slot::Running(running) => running.flow.call(),
            Slot::Idle | Slot::Ended { .. } => None,
        }
    }

    pub(in crate::daemon) fn retry_pass(&self, session_id: &str) -> Result<(), RpcFailure> {
        self.sessions
            .folder()
            .map_err(|error| RpcFailure::from(&error))?
            .retry_pass(session_id)
            .map_err(|error| RpcFailure::from(&error))?;
        self.passes.look();
        Ok(())
    }

    fn lock_alerting(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.alerting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_passing(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.passing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Accepts a session; capture and model initialization run on worker
    /// threads. `output` is an exact file for this session, in place of one in
    /// Aria's folders.
    pub(in crate::daemon) fn start(
        &self,
        output: Option<PathBuf>,
        notice: RecordingNotice,
        flow: SessionFlow,
    ) -> Result<SystemTranscriptionStarted, RpcFailure> {
        self.check_lifetime()?;
        let is_noticed = self.is_noticed(notice)?;
        let _files = self.lock_files();
        if let Some(running) = self.make_way(output.as_deref(), &flow)? {
            return Ok(running);
        }
        // `files` keeps another Start out until this one fills the slot.
        let decoder = self.decoder()?;
        // An unreadable settings file refuses the session rather than guess whether to save
        // history.
        let settings = self
            .settings
            .snapshot()
            .map_err(|error| RpcFailure::from(&error))?
            .settings;
        let language = SessionLanguage::new(settings.transcription_language.clone());
        let save = if settings.history_enabled {
            SaveHistory::On
        } else {
            SaveHistory::Off
        };
        let (sink, mut kept) = open_transcript(&self.home, &self.history, output, save)?;
        kept.stats = settings.is_stats_enabled().then(|| self.stats.clone());
        let text_only = if is_noticed {
            self.keep_audio(&mut kept, &settings).err()
        } else {
            Some(TextOnly::NotExplained)
        };
        self.begin(Beginning {
            decoder,
            language,
            sink,
            kept,
            text_only,
            flow,
        })
    }

    pub(in crate::daemon) fn pause(&self, session: &str) -> Result<(), RpcFailure> {
        self.flow_of(session)?
            .pause()
            .map_err(|error| RpcFailure::from(&error))
    }

    pub(in crate::daemon) fn go_on(&self, session: &str) -> Result<(), RpcFailure> {
        self.flow_of(session)?
            .go_on()
            .map_err(|error| RpcFailure::from(&error))
    }

    /// `None` leaves the microphone as it is. `deletes` also takes back what it
    /// recorded so far, even in a session that ended meanwhile.
    pub(in crate::daemon) fn set_microphone(
        &self,
        session: &str,
        is_wanted: Option<bool>,
        deletes: bool,
    ) -> Result<(), RpcFailure> {
        if let Some(is_wanted) = is_wanted {
            let set = self.flow_of(session).and_then(|flow| {
                flow.set_microphone(is_wanted)
                    .map_err(|error| RpcFailure::from(&error))
            });
            match set {
                Err(failure)
                    if deletes && !is_wanted && failure.code == RpcErrorCode::SessionChanged => {}
                set => set?,
            }
        }
        if deletes {
            erase_yours_so_far(&self.active, &self.sessions, session)?;
            self.passes.look();
        }
        Ok(())
    }

    pub(in crate::daemon) fn answer(
        &self,
        session: &str,
        question: u32,
        answer: Answer,
    ) -> Result<(), RpcFailure> {
        // Read before the answer ends the session.
        let (flow, capture_end, notice) = match &self.lock().slot {
            Slot::Running(running) if &**running.flow.session() == session => (
                running.flow.clone(),
                running.capture_end.clone(),
                running.notice(),
            ),
            Slot::Running(_) | Slot::Idle | Slot::Ended { .. } => {
                return Err(RpcFailure::from(&FlowError::Changed));
            }
        };
        let answered = flow
            .answer(question, answer)
            .map_err(|error| RpcFailure::from(&error))?;
        let Answered::StartsNew(app) = answered else {
            return Ok(());
        };
        // Two sessions never record at once.
        capture_end.wait();
        let flow = match app {
            Some(app) => SessionFlow::following(app, power::time_asleep()),
            None => SessionFlow::following_calls(power::time_asleep()),
        };
        self.start(None, notice, flow).map(drop)
    }

    pub(in crate::daemon) fn call_flow(&self) -> Result<SessionFlow, RpcFailure> {
        self.check_lifetime()?;
        Ok(SessionFlow::following_calls(power::time_asleep()))
    }

    pub(in crate::daemon) fn alerted_flow(&self, id: u32) -> Result<SessionFlow, RpcFailure> {
        self.check_lifetime()?;
        let asleep = power::time_asleep();
        self.alerts
            .call(id, Instant::now(), asleep, app_audio::in_use)
            .map(|call| SessionFlow::alerted(call, asleep))
            .ok_or_else(|| RpcFailure::from(&FlowError::Changed))
    }

    /// Returns whether the choice outlasts the daemon.
    pub(in crate::daemon) fn turn_off_call_alerts(&self, id: u32) -> Result<bool, RpcFailure> {
        self.alerts
            .turn_off(id, &self.settings)
            .map_err(|error| RpcFailure::from(&error))?
            .ok_or_else(|| RpcFailure::from(&FlowError::Changed))
    }

    pub(in crate::daemon) fn notes(&self) -> Arc<CallNotes> {
        Arc::clone(&self.notes)
    }

    pub(in crate::daemon) fn call_alert_settings(&self) -> alerts::CallAlertFollower {
        self.alerts.settings_follower()
    }

    fn flow_of(&self, session: &str) -> Result<FlowControl, RpcFailure> {
        match &self.lock().slot {
            Slot::Running(running) if &**running.flow.session() == session => {
                Ok(running.flow.clone())
            }
            Slot::Running(_) | Slot::Idle | Slot::Ended { .. } => {
                Err(RpcFailure::from(&FlowError::Changed))
            }
        }
    }

    fn check_lifetime(&self) -> Result<(), RpcFailure> {
        match self.lifetime {
            DaemonLifetime::Persistent => Ok(()),
            DaemonLifetime::OnDemand => Err(RpcFailure::new(
                RpcErrorCode::Unsupported,
                "transcription needs the persistent aria daemon; start `aria daemon`",
            )),
        }
    }

    /// Returns the session that runs, if any. Call it with `files` held.
    fn make_way(
        &self,
        output: Option<&Path>,
        flow: &SessionFlow,
    ) -> Result<Option<SystemTranscriptionStarted>, RpcFailure> {
        let mut active = self.lock();
        // Stop releases the slot immediately. `files` keeps this the only
        // Start while the previous capture lets go.
        if let Some(end) = active.closing_capture().cloned() {
            drop(active);
            end.wait();
            active = self.lock();
        }
        active.harvest();
        active.make_way();
        if let Slot::Running(running) = &active.slot {
            return Ok(Some(running.started(true)));
        }
        let is_taken =
            output.is_some_and(|output| active.writing().any(|path| is_same_path(path, output)));
        if is_taken || active.draining.len() >= MAX_DRAINING {
            return Err(RpcFailure::new(
                RpcErrorCode::Busy,
                "the last transcription is still writing its transcript; try again in a moment",
            ));
        }
        if flow.follows_calls() && active.watches.len() >= MAX_CALL_WATCHES {
            return Err(RpcFailure::new(
                RpcErrorCode::Busy,
                "still checking the last calls; try again in a moment",
            ));
        }
        Ok(None)
    }

    /// Call it with `files` held and the slot free.
    fn begin(&self, beginning: Beginning) -> Result<SystemTranscriptionStarted, RpcFailure> {
        let Beginning {
            decoder,
            language,
            sink,
            mut kept,
            text_only,
            flow,
        } = beginning;
        let speaker_model = decoder.speaker_model;
        let (transcript, saving) = (kept.path.clone(), kept.saving);
        let cancel = CancelToken::new();
        let events = SessionEvents::new(Arc::clone(&kept.session_id), self.events.clone());
        // The worker runs only a session Start sends it. A spawn that fails
        // drops the kept transcript, which ends it as interrupted.
        let (send, received) = mpsc::sync_channel::<Session>(1);
        let ending = Arc::new(OnceLock::new());
        let thread = thread::Builder::new()
            .name("aria-transcribe".into())
            .spawn({
                let events = events.clone();
                let cancel = cancel.clone();
                let ending = Arc::clone(&ending);
                let passes = Arc::clone(&self.passes);
                let language = language.clone();
                let alerts = Arc::clone(&self.alerts);
                let notes = Arc::clone(&self.notes);
                move || {
                    let ending = EndsOnPanic(ending);
                    // Start ended without sending one, so no session begins.
                    let Ok(session) = received.recv() else {
                        return;
                    };
                    let result = run(|| {
                        run_session(
                            &decoder.config,
                            &decoder.speaker,
                            speaker_model,
                            &decoder.vocabulary,
                            &events.emitter(),
                            session.capture,
                            session.recording,
                            session.yours,
                            session.sink,
                            &cancel,
                            &language,
                        )
                    });
                    drop(session.your_side);
                    finish(
                        result,
                        session.kept,
                        &ending.0,
                        &events,
                        &session.flow,
                        &notes,
                    );
                    passes.look();
                    alerts.wake();
                }
            })
            .map_err(|error| RpcFailure::new(RpcErrorCode::Internal, error_chain(&error)))?;
        // Capture starts only while `active` is held and fills the slot
        // before release, so a Stop never finds it running unseen.
        let mut active = self.lock();
        debug_assert!(
            !matches!(active.slot, Slot::Running(_)),
            "`files` keeps another Start out"
        );
        // A recording takes the machine from a session being finished.
        self.sessions.stop_finishing();
        self.sessions.stop_improving();
        // Leaves the microphone out, since what isn't saved can't be deleted
        // for sure.
        let flow = match text_only {
            None => flow,
            Some(_) => flow.without_microphone(),
        };
        let has_microphone = flow.has_microphone();
        let gate = AudioGate::new(flow.listen(), flow.follows_calls());
        let spawned = SystemAudioCapture::spawn(gate.clone());
        let (capture, mut recording) = match spawned {
            Ok(spawned) => spawned,
            Err(error) => {
                drop(active);
                drop(send);
                // The worker had nothing to run, so it has ended.
                let _ = thread.join();
                let failure = RpcFailure::from(&error);
                drop(sink);
                kept.finish(Err(failure.clone()));
                return Err(failure);
            }
        };
        kept.length = capture.length();
        let flow = FlowControl::new(flow, gate.clone(), capture.stopper(), events.clone());
        let alerts = Arc::clone(&self.alerts);
        if let Some(watch) = flow.clone().watch(
            capture.end(),
            {
                let alerts = Arc::clone(&alerts);
                move |now| alerts.seen(now)
            },
            {
                let alerts = Arc::clone(&alerts);
                move |app| alerts.find_site(app, call_site::name_of)
            },
            move || alerts.wake(),
        ) {
            active.watches.push(watch);
        }
        let audio = match text_only {
            None => Ok(kept
                .audio
                .as_mut()
                .and_then(|audio| audio.record(&capture, &mut recording))),
            Some(reason) => Err(reason),
        };
        let your_side = has_microphone
            .then(|| self.hear_your_side(&capture, gate, &kept, &events))
            .flatten();
        let (yours, your_side) = your_side.unzip();
        let running = ActiveSystemTranscription {
            stopper: capture.stopper(),
            capture_end: capture.end(),
            cancel,
            thread,
            ending,
            transcript,
            saving,
            speaker_model,
            language,
            audio,
            flow: flow.clone(),
            eraser: your_side.as_ref().map(YourSideCapture::eraser),
            length: capture.length(),
            your_audio: kept.audio.as_ref().and_then(RecordedSession::yours),
            erased: yours.as_ref().map(|feed| feed.erased.clone()),
        };
        let started = running.started(false);
        self.alerts.session_began(alerts::Session {
            capture_end: running.capture_end.clone(),
            length: running.length.clone(),
            flow: running.flow.clone(),
        });
        active.slot = Slot::Running(running);
        // A worker that already ended drops the session, which stops its
        // capture.
        let _ = send.send(Session {
            capture,
            recording,
            yours,
            your_side,
            sink,
            kept,
            flow,
        });
        drop(active);
        tracing::info!(
            keeps_audio = started.text_only.is_none(),
            "system transcription started"
        );
        Ok(started)
    }

    /// The session goes on without the microphone when that can't start.
    fn hear_your_side(
        &self,
        capture: &SystemAudioCapture,
        gate: AudioGate,
        kept: &KeptTranscript,
        events: &SessionEvents,
    ) -> Option<(YourSideFeed, YourSideCapture)> {
        let (hand_over, recordings) = mpsc::channel();
        let erased = Erased::default();
        let saver = kept.audio.as_ref().and_then(RecordedSession::yours);
        let session_id = Arc::clone(&kept.session_id);
        let sessions = Arc::clone(&self.sessions);
        let passes = Arc::clone(&self.passes);
        let preference = self.cache.microphone();
        let levels = events.clone();
        let your_side = YourSideCapture::spawn(
            capture,
            gate,
            self.reserved.clone(),
            move || input(&preference.borrow()),
            YourSideEvents {
                recorded: {
                    let saver = saver.clone();
                    move |recording: YourRecording| {
                        if let Some(saver) = &saver {
                            saver.record(recording.fork());
                        }
                        let _ = hand_over.send(recording);
                    }
                },
                erased: {
                    let erased = erased.clone();
                    move |range: Range<u64>| {
                        if !take_back(range, saver.as_ref(), &sessions, &session_id, &erased) {
                            passes.look();
                        }
                    }
                },
                level: move |level| {
                    levels.level(SideLevel {
                        side: Side::Yours,
                        level,
                    });
                },
            },
        );
        match your_side {
            Ok(your_side) => {
                let feed = YourSideFeed {
                    recordings,
                    erased,
                    is_read_again: kept.is_read_again(),
                };
                Some((feed, your_side))
            }
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "a session can't record the microphone");
                None
            }
        }
    }

    /// Whether the person knows that this session keeps audio.
    fn is_noticed(&self, notice: RecordingNotice) -> Result<bool, RpcFailure> {
        let version = match notice {
            RecordingNotice::OnScreen => return Ok(true),
            RecordingNotice::SeenBefore => return Ok(self.explanation.needed().is_none()),
            RecordingNotice::Missing => return Ok(false),
            RecordingNotice::Explained(version) => version,
        };
        match self.explanation.acknowledge(version) {
            Ok(()) => Ok(true),
            Err(error @ ExplanationError::UnknownVersion) => Err(RpcFailure::from(&error)),
            // They saw it, so this session keeps audio. The next one asks again.
            Err(error @ ExplanationError::Io(_)) => {
                tracing::warn!(error = %error_chain(&error), "the recording explanation will show again");
                Ok(true)
            }
        }
    }

    fn keep_audio(&self, kept: &mut KeptTranscript, settings: &Settings) -> Result<(), TextOnly> {
        let unavailable = |error: &dyn std::error::Error| {
            tracing::warn!(error = %error_chain(error), "a session runs without saved audio");
            TextOnly::StorageUnavailable
        };
        let audio = self
            .sessions
            .folder()
            .map_err(|error| unavailable(&error))?
            .begin(
                &kept.path,
                kept.saving,
                settings.transcription_audio_retention,
                &settings.transcription_language,
            )
            .map_err(|error| unavailable(&error))?;
        kept.session_id = Arc::from(audio.id());
        kept.audio = Some(audio);
        Ok(())
    }

    fn decoder(&self) -> Result<Decoder, RpcFailure> {
        let settings = self.cache.effective();
        let mut config = SystemTranscriptionConfig::load(&settings, &self.home)
            .map_err(|error| RpcFailure::new(RpcErrorCode::Internal, error_chain(&error)))?;
        config.engine =
            aria_voice::stt::resolve_system_transcription_fallback(config.engine, &self.home);
        let speaker = SpeakerConfig::load(&settings.speaker, &self.home);
        Ok(Decoder {
            config,
            // Checked once here, so the reply, status, and Started all agree.
            speaker_model: SpeakerModel::check(&speaker),
            speaker,
            // System transcription has no focused project, so it uses personal words only.
            vocabulary: self.vocabulary.personal(),
        })
    }

    /// Stops the running session, reporting a session that failed instead of
    /// stopping cleanly as that failure. A Start can follow once capture has
    /// closed, while this still waits for the last words.
    pub(in crate::daemon) fn stop(&self) -> Result<SystemTranscriptionStopped, RpcFailure> {
        stop(&self.active)
    }

    /// Gives up on a model still loading, whose session then waits to be
    /// finished.
    pub(in crate::daemon) fn shut_down(&self) -> Result<SystemTranscriptionStopped, RpcFailure> {
        self.sessions.stop_finishing();
        self.passes.stop();
        self.alerts.stop();
        self.sessions.stop_improving();
        {
            let active = self.lock();
            if let Slot::Running(session) = &active.slot {
                session.cancel.cancel();
            }
            for session in &active.draining {
                session.cancel.cancel();
            }
        }
        let stopped = self.stop();
        let sessions = self.lock().take_workers();
        let workers = [
            self.lock_passing().take(),
            self.lock_alerting().take(),
            self.lock_finishing().take(),
        ];
        // A worker can hold the last reference to this state, and then runs
        // this itself.
        for worker in workers.into_iter().flatten().chain(sessions) {
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
        stopped
    }

    pub(in crate::daemon) fn status(&self) -> SystemTranscriptionSnapshot {
        // Reads the disk before the lock. A disk that doesn't answer must not
        // keep a Stop from ending the capture.
        let explanation_needed = self.explanation.needed();
        let mut active = self.lock();
        active.harvest();
        let mut snapshot = SystemTranscriptionSnapshot {
            running: false,
            transcript: PathBuf::new(),
            speaker_model: SpeakerModel::Installed,
            ended: None,
            explanation_needed,
            audio_saving: None,
            text_only: None,
            unsupported_language: None,
            is_low_on_space: false,
            flow: None,
            call_alert: None,
        };
        let mut records = active.closing_capture().is_some();
        let mut folders = Vec::new();
        match &active.slot {
            Slot::Idle => {}
            Slot::Running(session) => {
                snapshot.running = true;
                records = !session.capture_end.has_come();
                snapshot.transcript = session.transcript.clone();
                snapshot.speaker_model = session.speaker_model;
                snapshot.audio_saving = match &session.audio {
                    Ok(Some(audio)) => Some(audio.now()),
                    Ok(None) => Some(AudioSaving::Incomplete),
                    Err(_) => None,
                };
                snapshot.text_only = session.audio.as_ref().err().copied();
                snapshot.unsupported_language = session
                    .language
                    .unsupported()
                    .map(|language| language.as_str().to_owned());
                snapshot.flow = Some(session.flow.snapshot());
                folders = session.folders(&self.home);
            }
            Slot::Ended {
                ending,
                speaker_model,
            } => {
                snapshot.transcript = ending.transcript.clone().unwrap_or_default();
                snapshot.speaker_model = *speaker_model;
                snapshot.ended = Some(match &ending.outcome {
                    Ok(reason) => Ended::Stopped(*reason),
                    Err(failure) => Ended::Failed(failure.clone()),
                });
            }
        }
        drop(active);
        snapshot.is_low_on_space = folders.iter().any(|folder| is_low_on_space(folder));
        if !records {
            snapshot.call_alert = self.alerts.current();
        }
        snapshot
    }

    /// `seen` holds the IDs of sessions whose deadline the person saw. For a
    /// client that `shows_sessions`, a cut-short session appears once, as a
    /// session.
    pub(in crate::daemon) fn unsaved(
        &self,
        shows_sessions: bool,
        seen: &[String],
        query: &str,
    ) -> Result<UnsavedListing, RpcFailure> {
        let mut listing = UnsavedListing {
            unsaved: self.unsaved_transcripts()?,
            sessions: Some(Vec::new()),
            editable: HashSet::new(),
            said: self.sessions.transcripts_saying(query),
        };
        if !shows_sessions {
            return Ok(listing);
        }
        let folder = match self.sessions.folder() {
            Ok(folder) => folder,
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "saved sessions could not be listed");
                listing.sessions = None;
                return Ok(listing);
            }
        };
        let history = self.history.storage().ok();
        let saved = folder
            .deadlines_seen(seen)
            .and_then(|()| self.sessions.observe(folder.saved(history.as_deref())))
            .map_err(|error| RpcFailure::from(&error))?;
        listing.unsaved.transcripts.retain(|transcript| {
            !saved
                .iter()
                .any(|session| transcript.name().strip_suffix(".txt") == Some(session.id.as_str()))
        });
        listing.editable = listing
            .unsaved
            .transcripts
            .iter()
            .filter_map(|transcript| self.sessions.editable_at(transcript.path()))
            .collect();
        listing.sessions = Some(saved);
        Ok(listing)
    }

    fn unsaved_transcripts(&self) -> Result<UnsavedTranscriptList, RpcFailure> {
        let _files = self.lock_files();
        self.unsaved_folder()?
            .list(&self.held())
            .map_err(|error| RpcFailure::from(&error))
    }

    /// Asks `proceed` before each transcript it reads.
    pub(super) fn update_search(&self, proceed: impl FnMut() -> bool) {
        let Some(search) = self.sessions.search() else {
            return;
        };
        // Half a list would drop the other half from the index.
        let (Ok(mut paths), Ok(unsaved)) = (
            self.history
                .read_store(|store| store.ended_transcript_paths()),
            TranscriptFolders::at(&self.home).unsaved_files(),
        ) else {
            return;
        };
        let held = self.held();
        paths.extend(unsaved.into_iter().filter(|path| !held.contains(path)));
        if let Err(error) = search.look(&paths, proceed) {
            self.sessions.search_failed(&error);
        }
    }

    pub(in crate::daemon) fn finish_session(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<(), RpcFailure> {
        let (folder, history) = self.sessions.with_history()?;
        let decoder = self.decoder()?;
        let save = self.sessions.save_history();
        // Held until the session is claimed, so a Start after it sees the claim.
        let active = self.lock();
        if active.writing().next().is_some() {
            return Err(RpcFailure::new(
                RpcErrorCode::Busy,
                "a transcription is running; finish this one after it ends",
            ));
        }
        let session = folder
            .start_finishing(session_id)
            .map_err(|error| RpcFailure::from(&error))?;
        folder.stop_improving();
        drop(active);
        let run = move || session.run(&decoder, &history, save);
        let thread = spawn_finishing(Arc::clone(&self.passes), run)
            .map_err(|error| RpcFailure::new(RpcErrorCode::Internal, error_chain(&error)))?;
        // One finishes at a time, so the thread this replaces has ended.
        *self.lock_finishing() = Some(thread);
        Ok(())
    }

    pub(in crate::daemon) fn restore_session(&self, session_id: &str) -> Result<(), RpcFailure> {
        let (folder, history) = self.sessions.with_history()?;
        let restored = folder.restore(session_id, &history, self.sessions.save_history());
        self.sessions
            .observe(restored)
            .map_err(|error| RpcFailure::from(&error))
    }

    pub(in crate::daemon) fn delete_session(&self, session_id: &str) -> Result<(), RpcFailure> {
        // A session that keeps only text has no claim that would refuse this.
        // Under `files`, since Start makes the file before it fills the slot.
        let is_written = {
            let _files = self.lock_files();
            self.writing()
                .iter()
                .any(|path| path.file_stem().is_some_and(|stem| stem == session_id))
        };
        if is_written {
            return Err(RpcFailure::new(
                RpcErrorCode::Busy,
                "that transcription is still running",
            ));
        }
        self.sessions.delete(session_id)
    }

    pub(in crate::daemon) fn transcript(
        &self,
        session_id: &str,
    ) -> Result<SessionTranscript, RpcFailure> {
        self.sessions
            .folder()
            .map_err(|error| RpcFailure::from(&error))?
            .transcript(session_id)
            .map_err(|error| RpcFailure::from(&error))
    }

    pub(in crate::daemon) fn rename_speaker(
        &self,
        session_id: &str,
        speaker: u32,
        speaker_name: &str,
    ) -> Result<SessionTranscript, RpcFailure> {
        let (folder, history) = self.sessions.with_history()?;
        let save = self.sessions.save_history();
        let renamed = folder.rename_speaker(session_id, speaker, speaker_name, &history, save);
        let renamed = self
            .sessions
            .observe(renamed)
            .map_err(|error| RpcFailure::from(&error))?;
        // A pass that looked meanwhile found the session taken.
        self.passes.look();
        Ok(renamed)
    }

    pub(in crate::daemon) fn read_unsaved(&self, name: &str) -> Result<UnsavedText, RpcFailure> {
        self.unsaved_folder()?
            .get(name)
            .and_then(|transcript| transcript.read())
            .map_err(|error| RpcFailure::from(&error))
    }

    pub(in crate::daemon) fn discard_unsaved(
        &self,
        name: &str,
        copied: Option<&CopiedText>,
    ) -> Result<(), RpcFailure> {
        let transcript = {
            let _files = self.lock_files();
            self.unsaved_folder()?
                .discardable(name, &self.held())
                .map_err(|error| RpcFailure::from(&error))?
        };
        // Without the lock, because it can wait for a session to stop being
        // finished, and a Start must not.
        self.sessions.discard(transcript, copied)
    }

    /// Opens `name` to read, for a copy the caller writes at `destination`.
    pub(in crate::daemon) fn export_unsaved(
        &self,
        name: &str,
        destination: &Path,
    ) -> Result<File, RpcFailure> {
        let _files = self.lock_files();
        self.unsaved_folder()?
            .open_to_export(name, destination, &self.held())
            .map_err(|error| RpcFailure::from(&error))
    }

    fn unsaved_folder(&self) -> Result<UnsavedFolder, RpcFailure> {
        self.history
            .open_unsaved_folder(&self.home)
            .map_err(|error| RpcFailure::from(&error))
    }

    fn writing(&self) -> Vec<PathBuf> {
        let mut active = self.lock();
        active.harvest();
        active.writing().cloned().collect()
    }

    /// The files whose final text isn't in them yet, whether a session still
    /// writes them or their text waits to go out.
    fn held(&self) -> Vec<PathBuf> {
        let mut held = self.writing();
        if let Ok(folder) = self.sessions.folder()
            && let Ok(unpublished) = folder.unpublished()
        {
            held.extend(unpublished);
        }
        held
    }

    fn lock_finishing(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.finishing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock(&self) -> MutexGuard<'_, Active> {
        lock(&self.active)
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
        if let Err(failure) = self.shut_down() {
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
    yours: Option<YourSideFeed>,
    /// After `capture`, since dropping this waits for the capture to end.
    your_side: Option<YourSideCapture>,
    sink: TranscriptFile,
    kept: KeptTranscript,
    flow: FlowControl,
}

/// Opens the session's file. Its entry, if any, ends through `history`.
fn open_transcript(
    home: &Path,
    history: &Arc<HistoryStore>,
    output: Option<PathBuf>,
    save: SaveHistory,
) -> Result<(TranscriptFile, KeptTranscript), RpcFailure> {
    let (sink, kept) = history
        .start_transcript(home, output, save)
        .map_err(|error| RpcFailure::from(&error))?;
    let wrote = sink.wrote();
    let kept = KeptTranscript::new(kept, wrote, Arc::clone(history))
        .map_err(|error| RpcFailure::from(&error))?;
    Ok((sink, kept))
}

/// A session's file and what keeps it. It ends exactly once: with the
/// session's outcome, or, dropped without one, as interrupted.
struct KeptTranscript {
    session_id: Arc<str>,
    path: PathBuf,
    saving: TranscriptSaving,
    history: Arc<HistoryStore>,
    length: RecordedLength,
    /// Taken when it ends.
    kept: Option<Kept>,
    wrote: Wrote,
    /// `None` when the session keeps only text.
    audio: Option<RecordedSession>,
    /// `None` when stats were off as it started.
    stats: Option<StatsRecorder>,
}

impl KeptTranscript {
    fn new(kept: Kept, wrote: Wrote, history: Arc<HistoryStore>) -> Result<Self, SessionError> {
        let session_id = SessionId::for_transcript(kept.path(), kept.saving())?;
        Ok(Self {
            session_id: Arc::from(session_id.as_str()),
            path: kept.path().to_path_buf(),
            saving: kept.saving(),
            history,
            length: RecordedLength::default(),
            kept: Some(kept),
            wrote,
            audio: None,
            stats: None,
        })
    }

    fn entry(&self) -> Option<u64> {
        match &self.kept {
            Some(Kept::History { id, .. }) => Some(*id),
            Some(Kept::HistoryOff(_) | Kept::HistoryFull(_) | Kept::Output(_)) | None => None,
        }
    }

    /// Whether a final pass transcribes its audio again.
    fn is_read_again(&self) -> bool {
        self.audio.is_some() && self.saving != TranscriptSaving::Output
    }

    /// `None` when the session kept no file.
    fn finish(mut self, heard: Result<Transcribed, RpcFailure>) -> Option<PathBuf> {
        self.end(heard)
    }

    fn end(&mut self, heard: Result<Transcribed, RpcFailure>) -> Option<PathBuf> {
        let (heard, failure) = match heard {
            Ok(heard) => (Some(heard), None),
            Err(failure) => (None, Some(failure)),
        };
        let stays = match self.kept.take()? {
            Kept::History { id, .. } => {
                self.history
                    .finish_transcript(id, self.length.get().as_millis() as u64, failure)
            }
            Kept::HistoryOff(session) | Kept::HistoryFull(session) => match session.finish() {
                Ok(kept) => kept.is_some(),
                Err(error) => {
                    tracing::warn!(error = %error_chain(&error), "a blank unsaved transcript could not be removed");
                    true
                }
            },
            Kept::Output(_) => true,
        };
        let transcript = stays.then(|| self.path.clone());
        if let Some(mut audio) = self.audio.take() {
            if let Ok(history) = self.history.storage() {
                audio.set_history(history);
            }
            audio.end(match (heard, &transcript) {
                (Some(heard), _) if !self.wrote.words() => match heard.left_out_words() {
                    true => SessionEnd::Undecided,
                    false => SessionEnd::Wordless,
                },
                (Some(heard), Some(transcript)) => {
                    SessionEnd::Whole(transcript.clone(), heard.lines)
                }
                // Cut short, or its words are gone with its file.
                _ => SessionEnd::CutShort,
            });
        }
        transcript
    }
}

impl Drop for KeptTranscript {
    fn drop(&mut self) {
        self.end(Err(RpcFailure::new(
            RpcErrorCode::Internal,
            TRANSCRIPTION_INTERRUPTED,
        )));
    }
}

/// A panic ends the session as any failure does, so its transcript is kept and
/// everyone who follows it hears of its end.
fn run(
    session: impl FnOnce() -> Result<Transcribed, SystemTranscriptionError>,
) -> Result<Transcribed, RpcFailure> {
    match panic::catch_unwind(AssertUnwindSafe(session)) {
        Ok(heard) => heard.map_err(|error| RpcFailure::from(&error)),
        Err(_) => Err(panicked()),
    }
}

/// Listeners can read history and stats as soon as they receive the final event.
/// Finish the history entry, queue any stats, and mark the session ended first.
fn finish(
    result: Result<Transcribed, RpcFailure>,
    kept: KeptTranscript,
    ending: &OnceLock<Ending>,
    events: &SessionEvents,
    flow: &FlowControl,
    notes: &CallNotes,
) {
    let entry = kept.entry();
    let call = flow.call_name();
    if let (Some(entry), Some(call)) = (entry, &call) {
        kept.history.name_call(entry, call);
    }
    let result = result.and_then(|heard| {
        if heard.has_disputed_words && !kept.is_read_again() {
            let error = SystemTranscriptionError::TranscriptionIncomplete;
            return Err(RpcFailure::from(&error));
        }
        Ok(heard)
    });
    let has_words = kept.wrote.words();
    let transcript_empty = !has_words && result.as_ref().is_ok_and(|heard| !heard.left_out_words());
    if let (Some(stats), Ok(_), true) = (&kept.stats, &result, has_words) {
        stats.record(Usage::transcription(kept.length.get()));
    }
    // Record the request before saving the end so a crash can't lose the note.
    let is_owed = result.is_ok()
        && kept.audio.is_some()
        && has_words
        && entry
            .zip(call.as_deref())
            .is_some_and(|(entry, call)| notes.owe(flow.session(), entry, Some(call)));
    let (outcome, transcript) = match result {
        Ok(heard) => {
            // The flow ends a session by stopping it.
            let reason = match heard.reason {
                StopReason::Asked => flow.end().unwrap_or(StopReason::Asked),
                reason
                @ (StopReason::AutoStop | StopReason::CallEnded | StopReason::Unanswered) => reason,
            };
            (Ok(reason), kept.finish(Ok(heard)))
        }
        Err(failure) => (Err(failure.clone()), kept.finish(Err(failure))),
    };
    let entry = entry.filter(|_| transcript.is_some());
    if is_owed
        && transcript.is_none()
        && let Err(failure) = notes.cancel(flow.session())
    {
        tracing::warn!(error = %failure, "a call without a transcript still owes a note");
    }
    let shown = transcript.as_deref().map(Arc::from);
    let stage = match &outcome {
        Ok(reason) => SystemTranscriptionStage::Stopped {
            reason: *reason,
            transcript: shown,
            entry,
            note_pending: is_owed && transcript.is_some(),
            transcript_empty,
        },
        Err(failure) => SystemTranscriptionStage::Failed {
            code: failure.code,
            transcript: shown,
            entry,
        },
    };
    let _ = ending.set(Ending {
        outcome,
        transcript,
    });
    events.emit(stage);
}

/// Takes `range` of your side out of a session, whether it runs or just ended.
/// Returns `false` when only the catalog could take it.
fn take_back(
    range: Range<u64>,
    saver: Option<&YourAudio>,
    sessions: &Sessions,
    session_id: &str,
    erased: &Erased,
) -> bool {
    let is_noted = saver.is_some_and(|saver| saver.erase(range.clone()));
    if !is_noted && let Err(failure) = sessions.erase_yours(session_id, range.clone()) {
        tracing::error!(error = %failure, "a dictation may stay in a session");
    }
    erased.push(range);
    is_noted
}

/// Takes back all the microphone recorded of `session` until now, whether it
/// runs or ended. It notes what goes before it deletes anything, so once this
/// returns, no crash and no failed save brings it back.
fn erase_yours_so_far(
    state: &Mutex<Active>,
    sessions: &Sessions,
    session: &str,
) -> Result<(), RpcFailure> {
    let note = |span| {
        sessions
            .erase_yours(session, span)
            .map_err(|failure| match failure.code {
                RpcErrorCode::UnsavedTranscriptMissing => RpcFailure::from(&FlowError::Changed),
                _ => failure,
            })
    };
    let live = match &lock(state).slot {
        Slot::Running(running) if &**running.flow.session() == session => Some(Live {
            capture_end: running.capture_end.clone(),
            length: running.length.clone(),
            eraser: running.eraser.clone(),
            audio: running.your_audio.clone(),
            erased: running.erased.clone(),
        }),
        Slot::Running(_) | Slot::Idle | Slot::Ended { .. } => None,
    };
    if let Some(live) = live
        && !live.capture_end.has_come()
    {
        let so_far = 0..live.length.recorded_to();
        note(so_far.clone())?;
        live.erase(so_far);
        // Until its capture ends, the microphone's thread still takes back what
        // it holds.
        if !live.capture_end.has_come() {
            return Ok(());
        }
    }
    note(0..u64::MAX)
}

fn spawn_finishing(
    passes: Arc<final_pass::Wake>,
    finish: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("aria-finish-session".into())
        .spawn(move || {
            finish();
            // Search needs its words, and the final pass it called off goes on.
            passes.look();
        })
}

fn stop(state: &Mutex<Active>) -> Result<SystemTranscriptionStopped, RpcFailure> {
    let ending = {
        let mut active = lock(state);
        active.harvest();
        match std::mem::replace(&mut active.slot, Slot::Idle) {
            Slot::Idle => return Ok(stopped_nothing(None)),
            Slot::Ended { ending, .. } => return Ok(stopped_nothing(ending.transcript)),
            Slot::Running(session) => {
                session.stopper.stop();
                for watch in &active.watches {
                    watch.wake();
                }
                let ending = Arc::clone(&session.ending);
                active.draining.push(session.into());
                ending
            }
        }
    };
    let ended = ending.wait();
    let reason = ended.outcome.clone()?;
    tracing::info!("system transcription stopped");
    Ok(SystemTranscriptionStopped {
        // A session that stopped itself before this stop reached it
        // was not running.
        was_running: reason == StopReason::Asked,
        transcript: ended.transcript.clone().unwrap_or_default(),
    })
}

fn lock(state: &Mutex<Active>) -> MutexGuard<'_, Active> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn stopped_nothing(transcript: Option<PathBuf>) -> SystemTranscriptionStopped {
    SystemTranscriptionStopped {
        was_running: false,
        transcript: transcript.unwrap_or_default(),
    }
}

impl ActiveSystemTranscription {
    /// How the person knows that the session replacing this one keeps audio.
    fn notice(&self) -> RecordingNotice {
        match self.audio {
            Err(TextOnly::NotExplained) => RecordingNotice::Missing,
            Ok(_) | Err(TextOnly::StorageUnavailable) => RecordingNotice::OnScreen,
        }
    }

    /// The folders it writes to, which can be on different disks.
    fn folders(&self, home: &Path) -> Vec<PathBuf> {
        let transcript = self.transcript.parent().map(Path::to_path_buf);
        let audio = self.audio.is_ok().then(|| home.join(sessions::DIRECTORY));
        transcript.into_iter().chain(audio).collect()
    }

    fn started(&self, already_running: bool) -> SystemTranscriptionStarted {
        SystemTranscriptionStarted {
            already_running,
            transcript: self.transcript.clone(),
            saving: self.saving,
            speaker_model: self.speaker_model,
            text_only: self.audio.as_ref().err().copied(),
            session_id: Arc::clone(self.flow.session()),
        }
    }
}

fn panicked() -> RpcFailure {
    RpcFailure::new(RpcErrorCode::Internal, "the transcription thread panicked")
}

impl Ending {
    fn panicked() -> Self {
        Self {
            outcome: Err(panicked()),
            transcript: None,
        }
    }
}

/// Publishes an ending even for a worker that panics, so nothing waits for
/// its last words forever.
struct EndsOnPanic(Arc<OnceLock<Ending>>);

impl Drop for EndsOnPanic {
    fn drop(&mut self) {
        self.0.get_or_init(Ending::panicked);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::time::Duration;

    use super::*;

    use aria_platform::app_audio::{App, AppAudio};
    use aria_voice::history::HistoryQuery;
    use aria_voice::system_transcription::{SeenCalls, SessionStage, Sound};

    use super::super::events::SessionEvent;
    use super::super::events::tests::{heard, unheard};

    fn history(directory: &Path) -> Arc<HistoryStore> {
        Arc::new(HistoryStore::open(
            &directory.join("history"),
            Arc::new(crate::daemon::storage::StorageKey::for_tests()),
        ))
    }

    fn chat_records(directory: &Path) -> Arc<crate::daemon::chat::ChatRecords> {
        Arc::new(crate::daemon::chat::ChatRecords::open(
            &directory.join("settings.toml"),
        ))
    }

    fn notes(directory: &Path, history: &Arc<HistoryStore>) -> Arc<CallNotes> {
        notes_telling(directory, history, SessionEventEmitter::unsubscribed())
    }

    fn notes_telling(
        directory: &Path,
        history: &Arc<HistoryStore>,
        events: SessionEventEmitter,
    ) -> Arc<CallNotes> {
        let cache = aria_settings::SettingsCache::open(
            directory.join("settings.toml"),
            directory.to_path_buf(),
        );
        let settings = Arc::new(aria_settings::SettingsStore::new(Arc::new(cache.unwrap())));
        let sessions = Sessions::new(
            directory.to_path_buf(),
            Arc::new(crate::daemon::storage::StorageKey::for_tests()),
            Arc::clone(history),
            Arc::clone(&settings),
            chat_records(directory),
            events,
        );
        CallNotes::new(Arc::new(sessions), settings)
    }

    fn ended_for(reason: StopReason) -> Transcribed {
        Transcribed {
            reason,
            lines: Vec::new(),
            has_dropped_words: false,
            has_disputed_words: false,
        }
    }

    fn everything() -> FlowControl {
        controlled("s", SessionFlow::hearing_everything())
    }

    fn controlled(session: &str, flow: SessionFlow) -> FlowControl {
        FlowControl::new(
            flow,
            AudioGate::new(None, false),
            Stopper::new(),
            SessionEvents::new(Arc::from(session), SessionEventEmitter::unsubscribed()),
        )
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

    /// A running session whose worker publishes it ended for `reason`, then
    /// exits once `release` fires.
    fn running(reason: StopReason, release: mpsc::Receiver<()>) -> Active {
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
        active(thread, ending)
    }

    fn active(thread: JoinHandle<()>, ending: Arc<OnceLock<Ending>>) -> Active {
        Active {
            slot: Slot::Running(ActiveSystemTranscription {
                stopper: Stopper::new(),
                capture_end: CaptureEnd::ended(),
                cancel: CancelToken::new(),
                thread,
                ending,
                transcript: PathBuf::from("/tmp/transcript.txt"),
                saving: TranscriptSaving::History,
                speaker_model: SpeakerModel::Installed,
                language: SessionLanguage::new(aria_kit::transcription::Language::Automatic),
                audio: Err(TextOnly::NotExplained),
                flow: everything(),
                eraser: None,
                length: RecordedLength::default(),
                your_audio: None,
                erased: None,
            }),
            draining: Vec::new(),
            watches: Vec::new(),
        }
    }

    pub(in crate::daemon) fn state(
        directory: &Path,
        lifetime: DaemonLifetime,
    ) -> Arc<SystemTranscriptionState> {
        let home = directory.to_path_buf();
        let cache = aria_settings::SettingsCache::open(home.join("settings.toml"), home.clone());
        let cache = Arc::new(cache.unwrap());
        let settings = Arc::new(aria_settings::SettingsStore::new(Arc::clone(&cache)));
        let history = history(directory);
        let sessions = Arc::new(Sessions::new(
            home.clone(),
            Arc::new(crate::daemon::storage::StorageKey::for_tests()),
            Arc::clone(&history),
            Arc::clone(&settings),
            chat_records(directory),
            SessionEventEmitter::unsubscribed(),
        ));
        let (vocabulary, _worker) = aria_indexer::Runtime::new(
            false,
            crate::daemon::vocabulary::personal_sources_in(directory),
            Arc::clone(&settings),
            home.clone(),
        );
        SystemTranscriptionState::spawn(
            lifetime,
            home,
            cache,
            settings,
            SessionEventEmitter::unsubscribed(),
            vocabulary,
            Records::without_stats(history),
            sessions,
            Gate::new(),
            ReservedAudio::default(),
        )
    }

    #[test]
    fn a_finished_session_wakes_search_and_the_next_final_pass() {
        let passes = Arc::new(final_pass::Wake::default());
        let (tell, told) = mpsc::channel();
        let finish = move || tell.send(()).unwrap();
        let finishing = spawn_finishing(Arc::clone(&passes), finish).unwrap();
        finishing.join().unwrap();
        told.recv().unwrap();

        let began = Instant::now();
        assert!(passes.wait(Duration::from_secs(10)));
        assert!(began.elapsed() < Duration::from_secs(5), "nobody asked");
    }

    #[test]
    fn a_shutdown_waits_for_the_threads_of_sessions_that_ended_before() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let ending = Arc::new(OnceLock::new());
        let is_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release, released) = mpsc::channel::<()>();
        let thread = thread::spawn({
            let (ending, is_done) = (Arc::clone(&ending), Arc::clone(&is_done));
            move || {
                let _ = released.recv();
                let _ = ending.set(Ending {
                    outcome: Ok(StopReason::Asked),
                    transcript: None,
                });
                thread::sleep(Duration::from_millis(100));
                is_done.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        let mut session = active(thread, ending);
        session.make_way();
        assert_eq!(session.draining.len(), 1);
        *state.lock() = session;
        release.send(()).unwrap();

        state.shut_down().unwrap();

        assert!(is_done.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn a_listing_during_shutdown_keeps_a_blank_transcript_until_the_first_words_arrive() {
        use std::io::Write;

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let (sink, kept) =
            open_transcript(directory.path(), &state.history, None, SaveHistory::Off).unwrap();
        let path = kept.path.clone();
        let mut writer = File::options().append(true).open(&path).unwrap();
        let (flush, ready) = mpsc::channel();
        let ending = Arc::new(OnceLock::new());
        let worker = thread::spawn({
            let ending = EndsOnPanic(Arc::clone(&ending));
            move || {
                ready.recv().unwrap();
                writeln!(writer, "[00:00:01] Hi.").unwrap();
                drop(sink);
                let transcript = kept.finish(Ok(ended_for(StopReason::Asked)));
                let _ = ending.0.set(Ending {
                    outcome: Ok(StopReason::Asked),
                    transcript,
                });
            }
        });
        let mut session = active(worker, ending);
        let Slot::Running(running) = &mut session.slot else {
            unreachable!()
        };
        running.transcript = path.clone();
        session.make_way();
        *state.lock() = session;

        let workers = state.lock().take_workers();
        assert!(state.unsaved_transcripts().unwrap().transcripts.is_empty());
        flush.send(()).unwrap();
        for worker in workers {
            worker.join().unwrap();
        }

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[00:00:01] Hi.\n");
        assert_eq!(
            state.unsaved_transcripts().unwrap().transcripts[0].path(),
            path
        );
    }

    #[test]
    fn stalled_call_watches_bound_only_calls_and_never_hold_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let (waiting, waited) = mpsc::channel();
        let mut releases = Vec::new();
        for _ in 0..MAX_CALL_WATCHES {
            let (release, released) = mpsc::channel::<()>();
            let waiting = waiting.clone();
            let watch = controlled("s", SessionFlow::following_calls(Duration::ZERO))
                .watch(
                    CaptureEnd::ended(),
                    |_| SeenCalls::default(),
                    |_| None,
                    move || {
                        waiting.send(()).unwrap();
                        let _ = released.recv();
                    },
                )
                .unwrap();
            waited.recv_timeout(Duration::from_secs(5)).unwrap();
            state.lock().watches.push(watch);
            releases.push(release);
        }

        {
            let _files = state.lock_files();
            let calls = SessionFlow::following_calls(Duration::ZERO);
            let failure = state.make_way(None, &calls).err().unwrap();
            assert_eq!(failure.code, RpcErrorCode::Busy);
            assert!(
                state
                    .make_way(None, &SessionFlow::hearing_everything())
                    .unwrap()
                    .is_none()
            );
        }

        let (done, ended) = mpsc::channel();
        let shutdown = thread::spawn(move || {
            state.shut_down().unwrap();
            drop(state);
            done.send(()).unwrap();
        });
        let result = ended.recv_timeout(Duration::from_secs(5));
        drop(releases);
        shutdown.join().unwrap();
        result.expect("a call watcher blocked shutdown");
    }

    #[test]
    fn a_session_hides_the_alert_while_it_records_and_not_while_it_writes() {
        let directory = tempfile::tempdir().unwrap();
        // On demand, so no thread looks at the real apps.
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let zoom = alerts::tests::in_call("us.zoom.xos");
        let brave = alerts::tests::in_call("com.brave.Browser");
        let mut now = Instant::now();
        let mut see = |apps: &[AppAudio]| state.alerts.see(&mut now, apps);
        let alert = || state.status().call_alert.map(|alert| alert.app.id);
        see(std::slice::from_ref(&zoom));
        assert_eq!(alert().as_deref(), Some("us.zoom.xos"));

        let (release, released) = mpsc::channel::<()>();
        let ending = Arc::new(OnceLock::new());
        let thread = thread::spawn({
            let ending = Arc::clone(&ending);
            move || {
                let _ = released.recv();
                let _ = ending.set(Ending {
                    outcome: Ok(StopReason::Asked),
                    transcript: None,
                });
            }
        });
        let capture_end = CaptureEnd::default();
        let mut running = active(thread, ending);
        if let Slot::Running(session) = &mut running.slot {
            session.capture_end = capture_end.clone();
        }
        *state.lock() = running;
        assert_eq!(alert(), None, "even before a look");
        state.alerts.session_began(alerts::Session {
            capture_end: capture_end.clone(),
            length: RecordedLength::of_audio(),
            flow: everything(),
        });
        see(std::slice::from_ref(&zoom));

        capture_end.set();
        see(&[zoom, brave]);
        assert!(state.status().running, "it writes its last words");
        assert_eq!(alert().as_deref(), Some("com.brave.Browser"));

        release.send(()).unwrap();
        state.stop().unwrap();
    }

    #[test]
    fn a_text_only_session_has_a_valid_id_but_no_editable_transcript() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let output = directory.path().join("call.txt");
        for (output, save) in [
            (None, SaveHistory::On),
            (None, SaveHistory::Off),
            (Some(output), SaveHistory::On),
        ] {
            let (_sink, kept) =
                open_transcript(directory.path(), &state.history, output, save).unwrap();

            // A malformed ID would return InvalidRequest instead.
            let failure = state.transcript(&kept.session_id).err().unwrap();
            assert_eq!(failure.code, RpcErrorCode::UnsavedTranscriptMissing);
        }
    }

    #[test]
    fn a_start_nobody_vouches_for_keeps_no_audio_even_after_the_explanation() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let is_noticed = |notice| state.is_noticed(notice).unwrap();
        assert!(!is_noticed(RecordingNotice::SeenBefore));

        let version = state.status().explanation_needed.unwrap();
        assert!(is_noticed(RecordingNotice::Explained(version)));

        assert!(!is_noticed(RecordingNotice::Missing));
        assert!(is_noticed(RecordingNotice::SeenBefore));
    }

    #[test]
    fn a_session_that_saves_audio_needs_space_for_it_too() {
        let home = Path::new("/Users/sam");
        let mut active = active(thread::spawn(|| {}), Arc::default());
        let Slot::Running(session) = &mut active.slot else {
            unreachable!()
        };
        assert_eq!(session.folders(home), [PathBuf::from("/tmp")]);

        session.audio = Ok(None);
        assert_eq!(
            session.folders(home),
            [
                PathBuf::from("/tmp"),
                PathBuf::from("/Users/sam/.aria/sessions")
            ]
        );
    }

    #[test]
    fn turning_alerts_off_from_an_alert_that_went_fails() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);

        let failure = state.turn_off_call_alerts(7).unwrap_err();

        assert_eq!(failure.code, RpcErrorCode::SessionChanged);
    }

    #[test]
    fn watching_for_calls_ends_with_the_daemon() {
        for settings in ["", "[transcription]\ncall_alerts = false\n"] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("settings.toml"), settings).unwrap();
            let state = state(directory.path(), DaemonLifetime::Persistent);
            assert_eq!(state.lock_alerting().is_some(), cfg!(target_os = "macos"));

            let (ended, has_ended) = mpsc::channel();
            thread::spawn(move || {
                state.shut_down().unwrap();
                let _ = ended.send(());
            });
            has_ended
                .recv_timeout(Duration::from_secs(10))
                .expect("nothing wakes the thread that watches");
        }
    }

    #[test]
    fn a_session_that_announced_its_end_no_longer_reads_running() {
        let (release, released) = mpsc::channel();
        let mut state = running(StopReason::AutoStop, released);
        let Slot::Running(active) = &state.slot else {
            unreachable!()
        };
        active.ending.wait();
        let (report, reported) = mpsc::channel();
        let reader = thread::spawn(move || {
            state.harvest();
            let _ = report.send(state);
        });
        let state = reported.recv_timeout(Duration::from_secs(5)).unwrap();
        release.send(()).unwrap();
        reader.join().unwrap();

        assert!(matches!(
            state.slot,
            Slot::Ended {
                ending: Ending {
                    outcome: Ok(StopReason::AutoStop),
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn what_the_microphone_recorded_goes_even_when_the_session_just_ended() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let kept = said_a_secret(&state);
        let (session_id, path) = (Arc::clone(&kept.session_id), kept.path.clone());

        // A stop took it from the slot, and it still writes its last words.
        state.set_microphone(&session_id, None, true).unwrap();
        drop(kept);

        let left = std::fs::read_to_string(&path).unwrap();
        assert_eq!(left, "[00:00:00] Speaker 1: Hi.\n");
        assert_eq!(listed(&state.history)[0].text, left);
        // It saved no audio, so nothing of it is left to take back.
        let failure = state.set_microphone(&session_id, None, true).unwrap_err();
        assert_eq!(failure.code, RpcErrorCode::SessionChanged);
    }

    #[test]
    fn deleting_what_you_said_leaves_the_microphone_to_the_call() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let kept = said_a_secret(&state);
        let (_release, released) = mpsc::channel::<()>();
        let ending = Arc::new(OnceLock::new());
        let ends = EndsOnPanic(Arc::clone(&ending));
        let thread = thread::spawn(move || {
            let _ending = ends;
            let _ = released.recv();
        });
        let mut active = active(thread, ending);
        let flow = controlled(
            &kept.session_id,
            SessionFlow::following_calls(Duration::ZERO),
        );
        if let Slot::Running(running) = &mut active.slot {
            running.flow = flow.clone();
        }
        *state.lock() = active;

        let before = flow.snapshot().microphone;
        state.set_microphone(&kept.session_id, None, true).unwrap();
        assert_eq!(flow.snapshot().microphone, before);
        state
            .set_microphone(&kept.session_id, Some(true), true)
            .unwrap();
        assert_ne!(flow.snapshot().microphone, before);
    }

    #[test]
    fn a_dictation_that_comes_late_leaves_a_session_that_saves_no_audio() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let kept = said_a_secret(&state);
        let (session_id, path) = (Arc::clone(&kept.session_id), kept.path.clone());

        // Nobody reads `erased` once the last words are written.
        take_back(
            0..32_000,
            None,
            &state.sessions,
            &session_id,
            &Erased::default(),
        );
        drop(kept);

        let left = std::fs::read_to_string(&path).unwrap();
        assert_eq!(left, "[00:00:00] Speaker 1: Hi.\n");
    }

    /// A session that still writes. Its file has one line of yours.
    fn said_a_secret(state: &SystemTranscriptionState) -> KeptTranscript {
        let (sink, mut kept) =
            open_transcript(&state.home, &state.history, None, SaveHistory::On).unwrap();
        drop(sink);
        std::fs::write(
            &kept.path,
            "[00:00:00] Speaker 1: Hi.\n\n[00:00:01] You: Secret.\n",
        )
        .unwrap();
        let settings = Settings::default();
        let audio = state.sessions.folder().unwrap().begin(
            &kept.path,
            kept.saving,
            settings.transcription_audio_retention,
            &settings.transcription_language,
        );
        kept.audio = Some(audio.unwrap());
        kept
    }

    #[test]
    fn a_stop_after_the_session_stopped_itself_stopped_nothing() {
        let (release, released) = mpsc::channel();
        release.send(()).unwrap();
        let state = Mutex::new(running(StopReason::AutoStop, released));

        let stopped = stop(&state).expect("the session ended cleanly");

        assert!(!stopped.was_running);
    }

    #[test]
    fn a_stop_keeps_the_slot_readable_but_the_next_capture_waits_for_the_tap() {
        static STOP: OnceLock<()> = OnceLock::new();

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path(), DaemonLifetime::OnDemand);
        let capture_end = CaptureEnd::default();
        let (flush, ready) = mpsc::channel();
        let ending = Arc::new(OnceLock::new());
        let worker = thread::spawn({
            let ending = EndsOnPanic(Arc::clone(&ending));
            move || {
                ready.recv().unwrap();
                let _ = ending.0.set(Ending {
                    outcome: Ok(StopReason::Asked),
                    transcript: None,
                });
            }
        });
        let mut session = active(worker, ending);
        let Slot::Running(running) = &mut session.slot else {
            unreachable!()
        };
        running.capture_end = capture_end.clone();
        running.stopper = Stopper::timed(|| {
            STOP.set(()).unwrap();
            Duration::ZERO
        });
        *state.lock() = session;
        let stopping = thread::spawn({
            let state = Arc::clone(&state);
            move || state.stop().unwrap()
        });
        STOP.wait();
        let (report, reported) = mpsc::channel();
        let (admit, admitted) = mpsc::channel();
        let starting = thread::spawn({
            let state = Arc::clone(&state);
            move || {
                report.send(state.writing()).unwrap();
                let _files = state.lock_files();
                let next = state.make_way(None, &SessionFlow::hearing_everything());
                admit.send(next.unwrap().is_none()).unwrap();
            }
        });
        let writing = reported.recv_timeout(Duration::from_secs(5));
        let early = admitted.recv_timeout(Duration::from_millis(100));
        capture_end.set();
        let next = admitted.recv_timeout(Duration::from_secs(5));
        flush.send(()).unwrap();
        starting.join().unwrap();
        assert!(stopping.join().unwrap().was_running);
        assert_eq!(writing.unwrap(), [PathBuf::from("/tmp/transcript.txt")]);
        assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
        assert!(next.unwrap());
    }

    #[test]
    fn a_stopped_session_frees_the_slot_while_it_writes_its_last_words() {
        let (release, released) = mpsc::channel::<()>();
        let (clean_up, cleanup) = mpsc::channel::<()>();
        let ending = Arc::new(OnceLock::new());
        let thread = thread::spawn({
            let ending = Arc::clone(&ending);
            move || {
                let _ = released.recv();
                let _ = ending.set(Ending {
                    outcome: Ok(StopReason::Asked),
                    transcript: Some(PathBuf::from("/tmp/transcript.txt")),
                });
                let _ = cleanup.recv();
            }
        });
        let state = Arc::new(Mutex::new(active(thread, ending)));
        let (answer, answered) = mpsc::channel();
        let stopping = thread::spawn({
            let state = Arc::clone(&state);
            move || answer.send(stop(&state)).unwrap()
        });
        while !matches!(lock(&state).slot, Slot::Idle) {
            thread::yield_now();
        }

        let writing: Vec<_> = lock(&state).writing().cloned().collect();
        release.send(()).unwrap();
        let stopped = answered
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        clean_up.send(()).unwrap();
        stopping.join().unwrap();

        assert_eq!(writing, [PathBuf::from("/tmp/transcript.txt")]);
        assert!(stopped.was_running);
        assert!(lock(&state).writing().next().is_none());
    }

    #[test]
    fn a_session_that_ended_itself_makes_way_before_its_last_words_are_out() {
        let (release, released) = mpsc::channel::<()>();
        let ending = Arc::new(OnceLock::new());
        let thread = thread::spawn({
            let ending = EndsOnPanic(Arc::clone(&ending));
            move || {
                let _ending = ending;
                let _ = released.recv();
            }
        });
        let mut state = active(thread, Arc::clone(&ending));

        state.make_way();

        assert!(matches!(state.slot, Slot::Idle));
        assert!(state.writing().eq([&PathBuf::from("/tmp/transcript.txt")]));
        release.send(()).unwrap();
        ending.wait();
        state.make_way();
        assert!(state.writing().next().is_none());
    }

    #[test]
    fn a_session_its_call_ended_says_so_and_owes_a_note() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let history = history(directory.path());
        let asked = Arc::new(OnceLock::<Arc<CallNotes>>::new());
        let owed_at_end = Arc::new(Mutex::new(Vec::new()));
        let notes = notes_telling(directory.path(), &history, {
            let (asked, owed_at_end) = (Arc::clone(&asked), Arc::clone(&owed_at_end));
            SessionEventEmitter::forwarded_by(move |_| {
                let owed = asked.get().unwrap().owed().unwrap().len();
                owed_at_end.lock().unwrap().push(owed);
            })
        });
        assert!(asked.set(Arc::clone(&notes)).is_ok());
        let app = App {
            id: "us.zoom.xos".into(),
            name: "Zoom".into(),
        };
        let end = |flow: SessionFlow, result: Result<Transcribed, RpcFailure>| {
            let (sink, mut kept) =
                open_transcript(directory.path(), &history, None, SaveHistory::On)
                    .expect("the session opens");
            std::fs::write(&kept.path, "[00:00:01] Hi.\n").expect("the transcript is written");
            drop(sink);
            let settings = Settings::default();
            let audio = notes.folder().unwrap().begin(
                &kept.path,
                kept.saving,
                settings.transcription_audio_retention,
                &settings.transcription_language,
            );
            kept.audio = Some(audio.unwrap());
            kept.wrote = Wrote::words_for_tests();
            let flow = controlled(&kept.session_id, flow);
            let now = Instant::now();
            let on = AppAudio {
                app: app.clone(),
                plays: true,
                records: true,
            };
            for (after, apps) in [(0, &[on][..]), (1, &[]), (6, &[])] {
                let now = now + Duration::from_secs(after);
                flow.look(
                    &CaptureEnd::default(),
                    now,
                    Duration::ZERO,
                    Some(apps),
                    &Sound::default(),
                    SeenCalls::default(),
                );
            }
            let ending = OnceLock::new();
            let (events, stages) = heard();
            finish(result, kept, &ending, &events, &flow, &notes);
            let last = stages.lock().unwrap().pop();
            (ending.into_inner().unwrap().outcome, last)
        };
        let pending = |stage| {
            matches!(
                stage,
                Some(SystemTranscriptionStage::Stopped {
                    note_pending: true,
                    ..
                })
            )
        };

        let call = SessionFlow::following(app.clone(), Duration::ZERO);
        let disputed = Transcribed {
            has_disputed_words: true,
            ..ended_for(StopReason::Asked)
        };
        let (outcome, stage) = end(call, Ok(disputed));
        assert!(matches!(outcome, Ok(StopReason::CallEnded)));
        let owed = notes.owed().unwrap();
        assert_eq!(owed.len(), usize::from(pending(stage)));
        assert_eq!(owed[0].owed.call.as_deref(), Some("Zoom"));
        let shown = || {
            let entry = listed(&history).remove(0);
            (entry.title, entry.application.map(|call| call.name))
        };
        assert_eq!(shown(), (None, Some("Zoom".to_owned())));
        assert_eq!(*owed_at_end.lock().unwrap(), [1], "a crash can't lose it");

        let (_, stage) = end(
            SessionFlow::hearing_everything(),
            Ok(ended_for(StopReason::Asked)),
        );
        assert!(!pending(stage), "a video is no call");
        assert_eq!(shown(), (None, None));
        let call = SessionFlow::following(app.clone(), Duration::ZERO);
        let (_, stage) = end(call, run(|| panic!("a bug")));
        assert!(
            matches!(
                stage,
                Some(SystemTranscriptionStage::Failed { entry: Some(_), .. })
            ),
            "part of a call is no call"
        );
        assert_eq!(
            shown(),
            (None, Some("Zoom".to_owned())),
            "it failed as Zoom"
        );
        assert_eq!(notes.owed().unwrap().len(), 1);
    }

    #[test]
    fn a_session_is_in_history_before_its_end_is_announced() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let history = history(directory.path());
        let (_sink, kept) = open_transcript(directory.path(), &history, None, SaveHistory::On)
            .expect("the session opens");
        std::fs::write(&kept.path, "Standup notes.").expect("the transcript is written");
        let listed_at_stop = Arc::new(Mutex::new(None));
        let forward = SessionEventEmitter::forwarded_by({
            let history = Arc::clone(&history);
            let listed_at_stop = Arc::clone(&listed_at_stop);
            move |event| {
                if let SessionEvent::Stage(SessionStage {
                    stage: SystemTranscriptionStage::Stopped { entry, .. },
                    ..
                }) = event
                {
                    let excerpts = listed(&history)
                        .into_iter()
                        .map(|listed| (Some(listed.id) == entry, listed.text))
                        .collect::<Vec<_>>();
                    *listed_at_stop.lock().unwrap() = Some(excerpts);
                }
            }
        });
        let events = SessionEvents::new(Arc::clone(&kept.session_id), forward);

        finish(
            Ok(ended_for(StopReason::Asked)),
            kept,
            &OnceLock::new(),
            &events,
            &everything(),
            &notes(directory.path(), &history),
        );

        assert_eq!(
            *listed_at_stop.lock().unwrap(),
            Some(vec![(true, "Standup notes.".to_owned())]),
            "it names its entry"
        );
    }

    #[test]
    fn only_a_session_with_words_counts_its_length_before_its_end_is_announced() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let history = history(directory.path());
        let notes = notes(directory.path(), &history);
        let length = Duration::from_secs(90);
        let counted = |wrote, result| {
            let (_sink, mut kept) =
                open_transcript(directory.path(), &history, None, SaveHistory::Off)
                    .expect("the session opens");
            let (stats, mut recorded) = StatsRecorder::recorded();
            kept.stats = Some(stats);
            kept.length = RecordedLength::lasting(length);
            kept.wrote = wrote;
            let (send, at_stop) = mpsc::channel();
            let recorded = Mutex::new(move || recorded.usage());
            let forward = SessionEventEmitter::forwarded_by(move |_| {
                let _ = send.send((recorded.lock().unwrap())());
            });
            let events = SessionEvents::new(Arc::clone(&kept.session_id), forward);
            finish(
                result,
                kept,
                &OnceLock::new(),
                &events,
                &everything(),
                &notes,
            );
            at_stop.recv().expect("the end is announced")
        };
        let ended = || Ok(ended_for(StopReason::Asked));

        assert_eq!(
            counted(Wrote::words_for_tests(), ended()),
            [Usage::transcription(length)]
        );
        assert_eq!(counted(Wrote::default(), ended()), []);
        assert_eq!(counted(Wrote::words_for_tests(), Err(panicked())), []);
    }

    #[test]
    fn an_empty_session_keeps_no_file_or_pending_note() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let history = history(directory.path());
        let (sink, kept) = open_transcript(directory.path(), &history, None, SaveHistory::On)
            .expect("the session opens");
        drop(sink);
        let path = kept.path.clone();
        let (events, stages) = heard();
        let ending = OnceLock::new();

        finish(
            Ok(ended_for(StopReason::AutoStop)),
            kept,
            &ending,
            &events,
            &everything(),
            &notes(directory.path(), &history),
        );

        assert!(!path.exists());
        assert!(matches!(
            stages.lock().unwrap()[..],
            [SystemTranscriptionStage::Stopped {
                transcript: None,
                entry: None,
                transcript_empty: true,
                note_pending: false,
                ..
            }]
        ));
        assert_eq!(
            ending.get().and_then(|ending| ending.transcript.clone()),
            None
        );
    }

    #[test]
    fn a_session_whose_only_words_were_left_out_waits_for_its_final_pass() {
        for (has_dropped_words, has_disputed_words) in
            [(true, false), (false, true), (false, false)]
        {
            let directory = tempfile::tempdir().unwrap();
            let history = history(directory.path());
            let notes = notes(directory.path(), &history);
            let (sink, mut kept) =
                open_transcript(directory.path(), &history, None, SaveHistory::On).unwrap();
            drop(sink);
            let folder = notes.folder().unwrap();
            let settings = Settings::default();
            let audio = folder.begin(
                &kept.path,
                kept.saving,
                settings.transcription_audio_retention,
                &settings.transcription_language,
            );
            kept.audio = Some(audio.unwrap());

            let (events, stages) = heard();
            finish(
                Ok(Transcribed {
                    has_dropped_words,
                    has_disputed_words,
                    ..ended_for(StopReason::CallEnded)
                }),
                kept,
                &OnceLock::new(),
                &events,
                &everything(),
                &notes,
            );

            let is_unsure = has_dropped_words || has_disputed_words;
            assert!(matches!(
                stages.lock().unwrap()[..],
                [SystemTranscriptionStage::Stopped { transcript_empty, .. }]
                    if transcript_empty != is_unsure
            ));

            assert_eq!(folder.waiting().unwrap().is_some(), is_unsure);
            assert!(listed(&history).is_empty());
        }
    }

    #[test]
    fn disputed_words_fail_a_session_that_nothing_reads_again() {
        let directory = tempfile::tempdir().unwrap();
        let history = history(directory.path());
        let (sink, kept) =
            open_transcript(directory.path(), &history, None, SaveHistory::On).unwrap();
        drop(sink);
        std::fs::write(&kept.path, "[00:00:01] Hi.\n").unwrap();
        let ending = OnceLock::new();

        finish(
            Ok(Transcribed {
                has_disputed_words: true,
                ..ended_for(StopReason::Asked)
            }),
            kept,
            &ending,
            &unheard(),
            &everything(),
            &notes(directory.path(), &history),
        );

        let failure = ending.into_inner().unwrap().outcome.unwrap_err();
        assert_eq!(failure.code, RpcErrorCode::TranscriptionIncomplete);
        assert_eq!(listed(&history).len(), 1, "what it has stays");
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
            Ok(ended_for(StopReason::Asked)),
            kept,
            &OnceLock::new(),
            &unheard(),
            &everything(),
            &notes(directory.path(), &Arc::new(HistoryStore::new())),
        );

        let folder = UnsavedFolder::open(directory.path(), None).expect("the unsaved folder");
        let listed = folder.list(&[]).expect("the unsaved transcripts list");
        let discarded = folder.discardable(&name, &[]);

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
