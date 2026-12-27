//! The assistant's note on a call. It is owed from the call's end until it is
//! written or cancelled, so neither a quit nor a crash loses it. It starts only
//! when a client asks, while the person sees who gets the transcript and can
//! stop it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use aria_assistant::chat::{PromptCall, PromptChoice, PromptInput, Ticket};
use aria_settings::config::AssistantId;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{CallNote, CallNoteSettings, SettingsStatus, SettingsStore};
use aria_voice::system_transcription::FlowError;
use aria_voice::system_transcription::sessions::{self, SessionError, SessionsFolder};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::super::chat::{ChatError, ChatRuntime, JobControl, JobEnd, PromptJob};
use super::super::operation;
use super::super::tasks::Supervised;
use super::sessions::Sessions;

pub(in crate::daemon) struct CallNotes {
    sessions: Arc<Sessions>,
    settings: Arc<SettingsStore>,
    /// By session, which has one run at a time.
    writing: Mutex<HashMap<String, Writing>>,
    forgotten_through: Mutex<u64>,
}

struct Writing {
    /// `None` until the run is admitted.
    ticket: Option<Ticket>,
    assistant_id: AssistantId,
    end: JobEnd,
    kind: Kind,
    /// `None` until the settings said which.
    prompt: Option<PromptChoice>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Writes the owed note.
    Owed(u64),
    /// The person asked for it, and it takes the place of the owed note.
    AskedAsOwed,
    /// The person asked for it, and an owed note stays owed.
    Asked,
}

impl Kind {
    fn is_note(self) -> bool {
        match self {
            Self::Owed(_) | Self::AskedAsOwed => true,
            Self::Asked => false,
        }
    }
}

impl Writing {
    fn join(&self) -> Result<Ticket, RpcFailure> {
        if self.end.was_cancelled() {
            return Err(RpcFailure::from(&FlowError::Changed));
        }
        self.ticket
            .ok_or_else(|| RpcFailure::from(&SessionError::Busy))
    }
}

pub(crate) struct OwedNote {
    pub(crate) owed: sessions::OwedNote,
    /// The run that writes it now, and who has the transcript.
    pub(crate) writing: Option<(Ticket, AssistantId)>,
}

pub(in crate::daemon) enum NoteStart {
    Now(Box<PromptJob>),
    /// An earlier request already started it.
    Before(Ticket),
}

/// One run of a session's note. Another can begin once this is dropped.
pub(in crate::daemon) struct NoteRun {
    notes: Arc<CallNotes>,
    session: String,
    end: JobEnd,
    kind: Kind,
}

impl CallNotes {
    pub(in crate::daemon) fn new(
        sessions: Arc<Sessions>,
        settings: Arc<SettingsStore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            sessions,
            settings,
            writing: Mutex::default(),
            forgotten_through: Mutex::default(),
        })
    }

    pub(in crate::daemon) fn owe(&self, session: &str, entry: u64, call: Option<&str>) -> bool {
        let before = self.settings.call_note();
        if !before.prompt().is_on() {
            return false;
        }
        // A later opt-in must not cover a call that ended while cleanup ran.
        let mut handled = self.lock_refusals();
        if self.follow(&mut handled).is_err() || *handled != before.refusals {
            return false;
        }
        let owe = || {
            self.folder()?
                .owe_note(session, entry, call)
                .map_err(|error| RpcFailure::from(&error))
        };
        let is_owed = owe().unwrap_or_else(|failure| {
            tracing::warn!(error = %failure, "a call gets no note");
            false
        });
        is_owed
            && self
                .follow(&mut handled)
                .is_ok_and(|now| now.refusals == before.refusals)
    }

    fn lock_refusals(&self) -> MutexGuard<'_, u64> {
        self.forgotten_through
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn follow_settings(&self) -> Result<CallNoteSettings, RpcFailure> {
        self.follow(&mut self.lock_refusals())
    }

    fn follow(&self, handled: &mut u64) -> Result<CallNoteSettings, RpcFailure> {
        let settings = self.settings.call_note();
        if *handled != settings.refusals {
            for writing in self.lock().values() {
                if matches!(writing.kind, Kind::Owed(_)) {
                    writing.end.cancel();
                }
            }
            self.folder()?
                .forget_notes()
                .map_err(|error| RpcFailure::from(&error))?;
            *handled = settings.refusals;
        }
        Ok(settings)
    }

    pub(in crate::daemon) fn settings_follower(
        self: &Arc<Self>,
        settings: watch::Receiver<SettingsStatus>,
    ) -> CallNoteFollower {
        CallNoteFollower {
            settings,
            notes: Arc::clone(self),
        }
    }

    /// The oldest call first. Empty while the settings give calls no note.
    pub(in crate::daemon) fn owed(&self) -> Result<Vec<OwedNote>, RpcFailure> {
        if !self.follow_settings()?.prompt().is_on() {
            return Ok(Vec::new());
        }
        let (folder, history) = self.sessions.with_history()?;
        let owed = self
            .sessions
            .observe(folder.owed_notes(&history))
            .map_err(|error| RpcFailure::from(&error))?;
        let writing = self.lock();
        Ok(owed
            .into_iter()
            .filter_map(|owed| {
                let writing = writing.get(&owed.session_id);
                let writing = writing.filter(|writing| writing.kind.is_note());
                if writing.is_some_and(|writing| writing.end.was_cancelled()) {
                    return None;
                }
                let writing =
                    writing.and_then(|writing| Some((writing.ticket?, writing.assistant_id)));
                Some(OwedNote { owed, writing })
            })
            .collect())
    }

    /// The run that writes the note now.
    pub(in crate::daemon) fn join(&self, session: &str) -> Result<Ticket, RpcFailure> {
        self.follow_settings()?;
        match self.lock().get(session) {
            Some(writing) if writing.kind.is_note() => writing.join(),
            _ => Err(RpcFailure::from(&FlowError::Changed)),
        }
    }

    /// `assistant_id` is who the person was told gets the transcript.
    pub(in crate::daemon) fn begin(
        self: &Arc<Self>,
        session: &str,
        assistant_id: AssistantId,
        chat: &ChatRuntime,
    ) -> Result<NoteStart, RpcFailure> {
        let settings = self.follow_settings()?;
        let prompt = match settings.prompt() {
            CallNote::Off => return Err(RpcFailure::from(&ChatError::PromptOff)),
            CallNote::MissingPrompt => return Err(RpcFailure::from(&ChatError::UnknownPrompt)),
            CallNote::BuiltInNote => PromptChoice::BuiltInNote,
            CallNote::Prompt(id) => PromptChoice::Stored(id.clone()),
        };
        let is_note = |run: &Writing| run.kind.is_note();
        let kind = Kind::Owed(settings.refusals);
        let run = match self.reserve(session, assistant_id, kind, is_note) {
            Ok(run) => run,
            Err(before) => return before.map(NoteStart::Before),
        };
        let (folder, history) = self.sessions.with_history()?;
        let entry = self
            .sessions
            .observe(folder.note_entry(session, &history))
            .map_err(|error| match error {
                SessionError::Missing | SessionError::InvalidId => {
                    RpcFailure::from(&FlowError::Changed)
                }
                error => RpcFailure::from(&error),
            })?;
        if let Some(writing) = self.lock().get_mut(session) {
            writing.prompt = Some(prompt.clone());
        }
        let prepared = chat.prepare_prompt(PromptCall {
            input: PromptInput::Entry(entry),
            prompt,
            application: None,
            tap_cancels: false,
            escape_cancels: false,
            output_mode: None,
        });
        match prepared {
            Ok(job) if job.request.assistant_id != assistant_id => Err(RpcFailure::new(
                RpcErrorCode::AssistantChanged,
                "another assistant would get this transcript now",
            )),
            Ok(mut job) => {
                job.note = Some(run);
                Ok(NoteStart::Now(Box::new(job)))
            }
            Err(error) => {
                run.settle(SessionsFolder::note_tried);
                Err(RpcFailure::from(&error))
            }
        }
    }

    /// The built-in note on a call shares the one run that a call's note has.
    /// When it is what the settings name, it takes the place of the owed note.
    pub(in crate::daemon) fn run_prompt(
        self: &Arc<Self>,
        call: PromptCall,
        chat: &ChatRuntime,
    ) -> Result<NoteStart, RpcFailure> {
        let entry = match (&call.prompt, &call.input) {
            (PromptChoice::BuiltInNote, PromptInput::Entry(entry)) => Some(*entry),
            _ => None,
        };
        let session = entry.map(|entry| self.sessions.session_of(entry));
        let session = session
            .transpose()
            .map_err(|error| RpcFailure::from(&error))?
            .flatten();
        if let Some(session) = &session {
            let is_settled = self.folder()?.has_settled_text(session.as_str());
            if !is_settled.map_err(|error| RpcFailure::from(&error))? {
                return Err(RpcFailure::from(&SessionError::Busy));
            }
        }
        let prepared = chat.prepare_prompt(call);
        let mut job = prepared.map_err(|error| RpcFailure::from(&error))?;
        if let Some(session) = session {
            let kind = if self.is_owed_built_in_note(session.as_str())? {
                Kind::AskedAsOwed
            } else {
                Kind::Asked
            };
            let assistant_id = job.request.assistant_id;
            let is_same = |run: &Writing| run.prompt == Some(PromptChoice::BuiltInNote);
            match self.reserve(session.as_str(), assistant_id, kind, is_same) {
                Ok(run) => job.note = Some(run),
                Err(before) => return before.map(NoteStart::Before),
            }
        }
        Ok(NoteStart::Now(Box::new(job)))
    }

    /// Whether the built-in note could write the session's owed note now.
    fn is_owed_built_in_note(&self, session: &str) -> Result<bool, RpcFailure> {
        let settings = match self.follow_settings() {
            Ok(settings) => settings,
            Err(failure) => {
                tracing::warn!(error = %failure, "owed notes wait to be deleted");
                return Ok(false);
            }
        };
        if !matches!(settings.prompt(), CallNote::BuiltInNote) {
            return Ok(false);
        }
        let (folder, history) = self.sessions.with_history()?;
        Ok(folder.note_entry(session, &history).is_ok())
    }

    /// Tells a later request which run writes the note.
    fn began(&self, session: &str, ticket: Ticket) {
        if let Some(writing) = self.lock().get_mut(session) {
            writing.ticket = Some(ticket);
        }
    }

    /// Also ends the run that writes the note, unless it is saving it already.
    pub(in crate::daemon) fn cancel(&self, session: &str) -> Result<(), RpcFailure> {
        // The note goes first. A run that begins now either finds none, or is
        // here to be ended.
        let forgotten = self.folder().and_then(|folder| {
            folder.forget_note(session).or_else(|error| match error {
                SessionError::InvalidId => Ok(()),
                error => Err(RpcFailure::from(&error)),
            })
        });
        if let Some(writing) = self.lock().get(session)
            && writing.kind.is_note()
        {
            writing.end.cancel();
        }
        forgotten
    }

    /// Fails with the run that writes the note already, or why nobody can join
    /// it.
    fn reserve(
        self: &Arc<Self>,
        session: &str,
        assistant_id: AssistantId,
        kind: Kind,
        joins: impl FnOnce(&Writing) -> bool,
    ) -> Result<NoteRun, Result<Ticket, RpcFailure>> {
        let mut writing = self.lock();
        if let Some(writing) = writing.get(session) {
            return Err(if joins(writing) {
                writing.join()
            } else {
                Err(RpcFailure::from(&SessionError::Busy))
            });
        }
        let end = JobEnd::default();
        writing.insert(
            session.to_owned(),
            Writing {
                ticket: None,
                assistant_id,
                end: end.clone(),
                kind,
                prompt: (!matches!(kind, Kind::Owed(_))).then_some(PromptChoice::BuiltInNote),
            },
        );
        Ok(NoteRun {
            notes: Arc::clone(self),
            session: session.to_owned(),
            end,
            kind,
        })
    }

    pub(in crate::daemon) fn folder(&self) -> Result<Arc<SessionsFolder>, RpcFailure> {
        self.sessions
            .folder()
            .map_err(|error| RpcFailure::from(&error))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Writing>> {
        self.writing.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl NoteRun {
    /// Whoever cancels the note, by its session or its run's ticket, ends the
    /// run through this.
    pub(in crate::daemon) fn end(&self) -> JobEnd {
        if let Kind::Owed(before) = self.kind
            && self.notes.settings.call_note().refusals != before
        {
            self.end.cancel();
        }
        self.end.clone()
    }

    /// Whether nobody hears of the note unless history keeps it.
    pub(in crate::daemon) fn needs_history(&self) -> bool {
        matches!(self.kind, Kind::Owed(_))
    }

    pub(in crate::daemon) fn admitted(&self, ticket: Ticket) {
        self.notes.began(&self.session, ticket);
    }

    /// Nothing writes the note by itself any more. If the daemon ends between
    /// the save and [`Self::ended`], the text would otherwise go out again.
    pub(in crate::daemon) fn saving(&self) {
        self.settle(SessionsFolder::note_tried);
    }

    /// The note was saved with a title for its call.
    pub(in crate::daemon) fn titled(&self) {
        self.notes.sessions.tell_changed_session(&self.session);
    }

    /// A run that the daemon's shutdown cuts short leaves its note owed.
    pub(in crate::daemon) fn ended(self, is_written: bool, control: &JobControl) {
        if is_written {
            self.settle(SessionsFolder::forget_note);
        } else if control.cancellation().is_cancelled() {
            self.cancelled(control);
        } else {
            self.settle(SessionsFolder::note_tried);
        }
    }

    pub(in crate::daemon) fn cancelled(self, control: &JobControl) {
        if control.was_cancelled() {
            self.settle(SessionsFolder::forget_note);
        }
    }

    fn settle(&self, settle: impl FnOnce(&SessionsFolder, &str) -> Result<(), SessionError>) {
        if !self.kind.is_note() {
            return;
        }
        let settled = self.notes.folder().and_then(|folder| {
            settle(&folder, &self.session).map_err(|error| RpcFailure::from(&error))
        });
        if let Err(failure) = settled {
            tracing::warn!(error = %failure, "a call's note may be written again");
        }
    }
}

impl Drop for NoteRun {
    fn drop(&mut self) {
        self.notes.lock().remove(&self.session);
        if !self.kind.is_note() {
            // An owed note was refused as busy meanwhile, and its client waits
            // for a change.
            self.notes.sessions.tell_changed_session(&self.session);
        }
    }
}

impl std::fmt::Debug for NoteRun {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NoteRun")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// Deletes the owed notes as soon as the person turns notes off, whether or not
/// a client asks for one.
pub(in crate::daemon) struct CallNoteFollower {
    settings: watch::Receiver<SettingsStatus>,
    notes: Arc<CallNotes>,
}

impl Supervised for CallNoteFollower {
    async fn run(mut self, shutdown: CancellationToken) {
        loop {
            self.settings.mark_unchanged();
            let notes = Arc::clone(&self.notes);
            let followed = tokio::task::spawn_blocking(move || notes.follow_settings()).await;
            match followed {
                Ok(Ok(_)) => {}
                Ok(Err(failure)) => {
                    tracing::warn!(error = %failure, "owed notes wait to be deleted");
                }
                Err(error) => tracing::error!(
                    reason = operation::join_failure(&error),
                    "following the settings of notes ended unexpectedly"
                ),
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                changed = self.settings.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::Path;
    use std::sync::mpsc::Receiver;

    use aria_assistant::chat::{AnswerShape, ChatStage, ChatStageKind};
    use aria_kit::cancel::CancelToken;
    use aria_settings::{AfterCall, PromptId, SettingsPatch};
    use aria_voice::system_transcription::sessions::SessionEnd;
    use aria_voice::system_transcription::{HeardLine, Kept, SaveHistory, Side, TranscriptFolders};

    use super::super::events::{SessionEvent, SessionEventEmitter};
    use super::*;
    use crate::daemon::chat::{ChatJob, FailingAssistant, Log, logging_assistants, runtime_with};
    use crate::daemon::history::HistoryStore;

    struct Ended {
        chat: ChatRuntime,
        notes: Arc<CallNotes>,
        session: String,
        entry: u64,
        stages: Receiver<ChatStage>,
    }

    /// Returns the session and the history entry of an ended call. Its text,
    /// "Ship it Friday.", isn't final yet.
    pub(in crate::daemon) fn ended_call(
        home: &Path,
        history: &HistoryStore,
        notes: &CallNotes,
    ) -> (String, u64) {
        said_in_call(
            home,
            history,
            notes,
            "[00:00:01] Ship it Friday.\n",
            Vec::new(),
        )
    }

    fn said_in_call(
        home: &Path,
        history: &HistoryStore,
        notes: &CallNotes,
        said: &str,
        lines: Vec<HeardLine>,
    ) -> (String, u64) {
        let (sink, kept) = TranscriptFolders::at(home)
            .start(None, history.storage().ok(), SaveHistory::On)
            .unwrap();
        drop(sink);
        let Kept::History { path, id } = &kept else {
            panic!("history is on");
        };
        std::fs::write(path, said).unwrap();
        let settings = aria_settings::Settings::default();
        let recorded = notes
            .folder()
            .unwrap()
            .begin(
                path,
                kept.saving(),
                settings.transcription_audio_retention,
                &settings.transcription_language,
            )
            .unwrap();
        let session = recorded.id().to_owned();
        history.finish_transcript(*id, 1_000, None);
        recorded.end(SessionEnd::Whole(path.clone(), lines));
        (session, *id)
    }

    fn ended(home: &Path, (chat, stages): (ChatRuntime, Receiver<ChatStage>)) -> Ended {
        let notes = chat.call_notes();
        let (session, entry) = ended_call(home, chat.history(), &notes);
        Ended {
            chat,
            notes,
            session,
            entry,
            stages,
        }
    }

    fn replying(home: &Path) -> Ended {
        ended(
            home,
            runtime_with(home, logging_assistants(&Arc::default())),
        )
    }

    impl Ended {
        fn owes(&self) -> bool {
            self.notes.owe(&self.session, self.entry, Some("Zoom"))
        }

        fn is_owed(&self) -> bool {
            !self.notes.owed().unwrap().is_empty()
        }

        fn finalize(&self) {
            let folder = self.notes.folder().unwrap();
            folder.make_final_for_tests(&self.session).unwrap();
        }

        fn failure(&self) -> RpcErrorCode {
            loop {
                let stage = self.stages.recv_timeout(std::time::Duration::from_secs(5));
                if let ChatStageKind::Failed { code, .. } = stage.expect("the run ends").kind {
                    return code;
                }
            }
        }

        fn begin(&self) -> Result<NoteStart, RpcErrorCode> {
            self.notes
                .begin(&self.session, AssistantId::DEFAULT, &self.chat)
                .map_err(|failure| failure.code)
        }

        fn ask(&self) -> Result<NoteStart, RpcErrorCode> {
            let call = PromptCall {
                input: PromptInput::Entry(self.entry),
                prompt: PromptChoice::BuiltInNote,
                application: None,
                tap_cancels: false,
                escape_cancels: false,
                output_mode: None,
            };
            self.notes
                .run_prompt(call, &self.chat)
                .map_err(|failure| failure.code)
        }

        fn title(&self) -> Option<String> {
            let entry = self.chat.history().get(self.entry).unwrap();
            entry.title.map(|title| title.as_str().to_owned())
        }

        fn built_in_note(&self) -> PromptJob {
            match self.ask() {
                Ok(NoteStart::Now(job)) => *job,
                _ => panic!("nothing writes it yet"),
            }
        }

        fn job(&self) -> PromptJob {
            match self.begin() {
                Ok(NoteStart::Now(job)) => *job,
                Ok(NoteStart::Before(ticket)) => panic!("{ticket} runs already"),
                Err(code) => panic!("{code:?}"),
            }
        }

        fn write(&self) {
            self.execute(self.job(), CancellationToken::new());
        }

        fn execute(&self, job: PromptJob, shutdown: CancellationToken) {
            let job = ChatJob::Prompt(job);
            let control = JobControl::new(job.end(), CancelToken::never(), shutdown);
            self.chat.execute(Ticket(1), job, &control);
        }

        fn results(&self) -> Vec<String> {
            let results = self.chat.history().results(self.entry).unwrap();
            results
                .into_iter()
                .map(|result| result.prompt_name)
                .collect()
        }

        fn set(&self, after_call: AfterCall) {
            let patch = SettingsPatch {
                transcription_after_call: Some(after_call),
                ..SettingsPatch::default()
            };
            self.patch(patch);
        }

        fn patch(&self, patch: SettingsPatch) {
            let revision = self.chat.settings().snapshot().unwrap().revision;
            self.chat.settings().update(revision, patch).unwrap();
        }
    }

    #[test]
    fn a_note_is_owed_until_it_is_written_and_only_from_a_final_transcript() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        assert!(call.owes());
        assert_eq!(call.begin().err(), Some(RpcErrorCode::Busy));
        assert!(call.is_owed());

        call.finalize();
        let job = call.job();
        assert_eq!(job.request.name, "Note");
        assert!(job.request.text.contains("Ship it Friday."));
        drop(job);
        assert!(call.is_owed(), "a run that never began wrote nothing");
        call.write();

        assert_eq!(call.results(), ["Note"]);
        assert!(!call.is_owed());
        assert_eq!(call.begin().err(), Some(RpcErrorCode::SessionChanged));
    }

    fn titling(home: &Path, title: &str) -> (Ended, Arc<Mutex<Log>>, Receiver<SessionEvent>) {
        let log = Arc::new(Mutex::new(Log {
            title: Some(title.to_owned()),
            ..Log::default()
        }));
        let (mut chat, stages) = runtime_with(home, logging_assistants(&log));
        let (tell, told) = std::sync::mpsc::channel();
        chat.tell_sessions(SessionEventEmitter::forwarded_by(move |event| {
            let _ = tell.send(event);
        }));
        (ended(home, (chat, stages)), log, told)
    }

    #[test]
    fn a_note_titles_its_call_once_and_tells_followers() {
        let home = tempfile::tempdir().unwrap();
        let (call, log, told) = titling(home.path(), "Friday release");
        assert!(call.owes());
        call.finalize();
        let changed = SessionEvent::TranscriptChanged(Some(call.session.as_str().into()));
        let heard = || told.try_iter().filter(|event| *event == changed).count();
        heard();
        call.write();
        assert_eq!(call.title().as_deref(), Some("Friday release"));
        assert_eq!(heard(), 1);

        log.lock().unwrap().title = Some("Another".to_owned());
        call.execute(call.built_in_note(), CancellationToken::new());
        assert_eq!(call.results().len(), 2);
        assert_eq!(call.title().as_deref(), Some("Friday release"));
    }

    #[test]
    fn a_note_from_run_prompt_titles_a_call_too() {
        let home = tempfile::tempdir().unwrap();
        let (call, _log, _told) = titling(home.path(), "Friday release");
        call.finalize();
        call.execute(call.built_in_note(), CancellationToken::new());
        assert_eq!(call.title().as_deref(), Some("Friday release"));
    }

    #[test]
    fn a_title_given_while_the_note_is_written_stays() {
        let home = tempfile::tempdir().unwrap();
        let (call, log, _told) = titling(home.path(), "Friday release");
        assert!(call.owes());
        call.finalize();
        let (history, entry) = (Arc::clone(call.chat.history()), call.entry);
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            let mine = aria_voice::history::Title::new("Mine").unwrap();
            history.rename(entry, Some(&mine)).unwrap();
        }));

        call.write();

        assert_eq!(call.results().len(), 1);
        assert_eq!(call.title().as_deref(), Some("Mine"));
    }

    #[test]
    fn a_note_that_is_not_saved_gives_no_title() {
        let home = tempfile::tempdir().unwrap();
        let (call, log, _told) = titling(home.path(), "Friday release");
        assert!(call.owes());
        call.finalize();
        log.lock().unwrap().reply = Some(" \n".to_owned());
        call.write();
        assert_eq!(call.title(), None, "a blank note");

        log.lock().unwrap().reply = None;
        let (notes, session) = (Arc::clone(&call.notes), call.session.clone());
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            notes.cancel(&session).unwrap();
        }));
        call.write();
        assert_eq!(call.title(), None, "a cancelled one");
    }

    #[test]
    fn a_stored_prompt_asks_for_no_title_and_gives_none() {
        use aria_settings::{Prompt, PromptKind, Prompts};
        let home = tempfile::tempdir().unwrap();
        let (call, log, _told) = titling(home.path(), "Friday release");
        let id = PromptId::new("recap").unwrap();
        let file = home.path().join("recap.md");
        std::fs::write(&file, "Recap it.").unwrap();
        let kind = PromptKind::Compose;
        let prompt = Prompt::new(id.clone(), "Recap".to_owned(), kind, file, true, None);
        call.patch(SettingsPatch {
            prompts: Some(Prompts::new(vec![prompt.unwrap()]).unwrap()),
            transcription_after_call: Some(AfterCall::Prompt(id)),
            ..SettingsPatch::default()
        });
        assert!(call.owes());
        call.finalize();
        call.write();

        assert_eq!(call.results(), ["Recap"]);
        assert_eq!(call.title(), None);
        assert_eq!(log.lock().unwrap().shapes, [AnswerShape::Text]);
    }

    #[test]
    fn a_note_survives_the_daemon_and_not_the_person_who_stops_it() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        assert!(call.owes());
        call.finalize();
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        call.execute(call.job(), shutdown);
        assert!(call.is_owed());

        let job = call.job();
        job.note.as_ref().unwrap().end().cancel();
        call.execute(job, CancellationToken::new());
        assert!(!call.is_owed());
        assert_eq!(call.results(), [""; 0]);
    }

    #[test]
    fn a_note_that_failed_waits_for_the_person_to_try_again() {
        let home = tempfile::tempdir().unwrap();
        let failing = runtime_with(home.path(), |_| FailingAssistant { signed_out: false });
        let call = ended(home.path(), failing);
        assert!(call.owes());
        call.finalize();
        call.write();

        assert!(!call.is_owed(), "nothing tries again by itself");
        assert!(matches!(call.begin(), Ok(NoteStart::Now(_))));
    }

    #[test]
    fn a_note_that_cannot_be_saved_waits_too() {
        let too_long = "x".repeat(aria_voice::history::MAX_ENTRY_BYTES + 1);
        for reply in [" \n".to_owned(), too_long] {
            let home = tempfile::tempdir().unwrap();
            let log = Log {
                reply: Some(reply),
                ..Log::default()
            };
            let assistants = logging_assistants(&Arc::new(Mutex::new(log)));
            let call = ended(home.path(), runtime_with(home.path(), assistants));
            assert!(call.owes());
            call.finalize();
            call.write();

            assert_eq!(call.results(), [""; 0]);
            assert!(matches!(call.begin(), Ok(NoteStart::Now(_))));
        }
    }

    #[test]
    fn turning_notes_off_deletes_what_is_owed_and_ends_a_run() {
        use aria_settings::{Prompt, PromptKind, Prompts};
        let prompts = |home: &Path, is_enabled| {
            let id = PromptId::new("recap").unwrap();
            let file = home.join("recap.md");
            std::fs::write(&file, "Recap it.").unwrap();
            let prompt = Prompt::new(
                id,
                "Recap".to_owned(),
                PromptKind::Compose,
                file,
                is_enabled,
                None,
            );
            Prompts::new(vec![prompt.unwrap()]).unwrap()
        };
        let after = |after_call| SettingsPatch {
            transcription_after_call: Some(after_call),
            ..SettingsPatch::default()
        };
        let keeps_history = |is_on| SettingsPatch {
            history_enabled: Some(is_on),
            ..SettingsPatch::default()
        };
        let with = |prompts| SettingsPatch {
            prompts: Some(prompts),
            ..SettingsPatch::default()
        };
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        call.patch(with(prompts(home.path(), true)));
        call.set(AfterCall::Prompt(PromptId::new("recap").unwrap()));
        call.finalize();
        for (off, on) in [
            (after(AfterCall::Nothing), {
                after(AfterCall::Prompt(PromptId::new("recap").unwrap()))
            }),
            (keeps_history(false), keeps_history(true)),
            (with(prompts(home.path(), false)), {
                with(prompts(home.path(), true))
            }),
            (with(Prompts::default()), with(prompts(home.path(), true))),
        ] {
            assert!(call.owes());
            let run = call.job();
            let end = run.note.as_ref().unwrap().end();
            call.notes.began(&call.session, Ticket(7));
            call.patch(off);
            call.patch(on);

            assert_eq!(call.begin().err(), Some(RpcErrorCode::SessionChanged));
            assert!(end.was_cancelled());
            assert!(!call.is_owed());
            call.execute(run, CancellationToken::new());
            assert_eq!(call.results(), [""; 0], "nothing was sent");
            assert_eq!(call.begin().err(), Some(RpcErrorCode::SessionChanged));
        }
        assert!(call.owes());
        call.write();
        assert_eq!(call.results(), ["Recap"]);
    }

    #[test]
    fn a_prepared_note_respects_an_opt_out_but_a_manual_prompt_still_runs() {
        let home = tempfile::tempdir().unwrap();
        let (call, log, _) = titling(home.path(), "Friday release");
        call.finalize();
        assert!(call.owes());
        let automatic = call.job();
        call.set(AfterCall::Nothing);
        call.set(AfterCall::BuiltInNote);
        call.execute(automatic, CancellationToken::new());
        assert!(log.lock().unwrap().prompts.is_empty());

        assert!(call.owes());
        let manual = call.built_in_note();
        call.set(AfterCall::Nothing);
        call.set(AfterCall::BuiltInNote);
        call.notes.follow_settings().unwrap();
        call.execute(manual, CancellationToken::new());
        assert_eq!(call.results(), ["Note"]);
    }

    #[tokio::test]
    async fn a_change_of_the_settings_alone_deletes_what_is_owed() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        assert!(call.owes());
        let shutdown = CancellationToken::new();
        let follower = call.notes.settings_follower(call.chat.cache().status());
        let follower = tokio::spawn(follower.run(shutdown.clone()));
        call.set(AfterCall::Nothing);
        call.set(AfterCall::BuiltInNote);

        let folder = call.notes.folder().unwrap();
        let store = call.chat.history().storage().unwrap();
        let limit = std::time::Duration::from_secs(10);
        tokio::time::timeout(limit, async {
            while !folder.owed_notes(&store).unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("nobody asked for the notes");
        shutdown.cancel();
        follower.await.unwrap();
    }

    #[test]
    fn a_call_that_ends_with_notes_off_never_waits_for_another_opt_in() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        call.set(AfterCall::Nothing);
        let cleanup = call.notes.lock_refusals();
        let (done, ended) = std::sync::mpsc::channel();
        let notes = Arc::clone(&call.notes);
        let session = call.session.clone();
        let entry = call.entry;
        let worker = std::thread::spawn(move || {
            done.send(notes.owe(&session, entry, Some("Zoom"))).unwrap();
        });
        let owed = ended.recv_timeout(std::time::Duration::from_secs(5));
        call.set(AfterCall::BuiltInNote);
        drop(cleanup);
        worker.join().unwrap();
        assert!(!owed.unwrap());
        assert!(!call.is_owed());
    }

    #[test]
    fn a_refusal_that_waited_to_be_carried_out_takes_no_later_note_along() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        assert!(call.owes());
        call.finalize();
        let job = call.job();
        call.set(AfterCall::Nothing);
        call.set(AfterCall::BuiltInNote);

        let (session, entry) = ended_call(home.path(), call.chat.history(), &call.notes);
        assert!(call.notes.owe(&session, entry, Some("Zoom")));
        call.notes.follow_settings().unwrap();
        call.execute(job, CancellationToken::new());
        assert!(call.results().is_empty());
        let owed = call.notes.owed().unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].owed.session_id, session);
    }

    #[test]
    fn a_stop_forgets_the_note_before_it_looks_for_a_run() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        assert!(call.owes());
        let folder = call.notes.folder().unwrap();
        let store = call.chat.history().storage().unwrap();
        std::thread::scope(|scope| {
            // Keeps the stop from seeing the runs.
            let writing = call.notes.lock();
            scope.spawn(|| call.notes.cancel(&call.session).unwrap());
            let began = std::time::Instant::now();
            while !folder.owed_notes(&store).unwrap().is_empty() {
                let waited = began.elapsed();
                assert!(
                    waited < std::time::Duration::from_secs(5),
                    "a run could begin"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            drop(writing);
        });
    }

    #[test]
    fn a_deleted_transcript_ends_its_note() {
        let home = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log {
            waits_for_cancel: true,
            ..Log::default()
        }));
        let call = ended(
            home.path(),
            runtime_with(home.path(), logging_assistants(&log)),
        );
        assert!(call.owes());
        call.finalize();
        let (notes, session) = (Arc::clone(&call.notes), call.session.clone());
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            notes.sessions.delete(&session).unwrap();
        }));

        call.write();

        assert!(log.lock().unwrap().prompts.is_empty(), "it ran on");
        assert_eq!(call.failure(), RpcErrorCode::HistoryMissing);
        assert_eq!(call.begin().err(), Some(RpcErrorCode::SessionChanged));
    }

    #[test]
    fn a_note_whose_words_changed_says_so_and_can_be_tried_again() {
        let home = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log {
            waits_for_cancel: true,
            ..Log::default()
        }));
        let (chat, stages) = runtime_with(home.path(), logging_assistants(&log));
        let notes = chat.call_notes();
        let said = "[00:00:00] Hi.\n\n[00:00:01] You: Secret.\n";
        let lines = [(Side::Theirs, 0, "Hi."), (Side::Yours, 1, "Secret.")];
        let lines = lines.map(|(side, second, text)| {
            HeardLine::for_tests(side, std::time::Duration::from_secs(second), text)
        });
        let (session, entry) =
            said_in_call(home.path(), chat.history(), &notes, said, lines.to_vec());
        let call = Ended {
            chat,
            notes,
            session: session.clone(),
            entry,
            stages,
        };
        assert!(call.owes());
        call.finalize();
        let call_notes = Arc::clone(&call.notes);
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            let sessions = &call_notes.sessions;
            sessions.erase_yours(&session, 0..u64::MAX).unwrap();
        }));

        call.write();

        assert!(log.lock().unwrap().prompts.is_empty(), "it ran on");
        assert_eq!(call.failure(), RpcErrorCode::HistoryChanged);
        assert!(call.job().request.text.contains("Hi."));
    }

    #[test]
    fn a_note_that_was_saved_is_never_written_again_even_if_it_stays_owed() {
        use aria_platform::sqlite::{Database, DriftedMode, Ownership, Policy};
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        assert!(call.owes());
        call.finalize();
        let Ended {
            chat,
            notes,
            session,
            entry,
            stages,
        } = call;
        drop((chat, notes, stages));
        // As when the daemon ends right after the save.
        let policy = Policy {
            max_bytes: u64::MAX,
            busy_timeout: std::time::Duration::ZERO,
            ownership: Ownership::Exclusive {
                lock: "sessions.lock",
            },
            drifted_mode: DriftedMode::Refuse,
        };
        let sessions = Database::open_existing(
            &home.path().join(".aria/sessions/sessions.db"),
            &policy,
            &aria_platform::sqlite::AtRest::for_tests(),
            &CancelToken::never(),
        )
        .unwrap();
        let refuse = "CREATE TRIGGER refuse BEFORE DELETE ON owed_notes
             BEGIN SELECT RAISE(ABORT,'full'); END";
        sessions.execute_batch(refuse).unwrap();
        drop(sessions);
        let (chat, stages) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let call = Ended {
            notes: chat.call_notes(),
            chat,
            session,
            entry,
            stages,
        };

        call.write();

        assert_eq!(call.results(), ["Note"]);
        assert!(!call.is_owed());
    }

    #[test]
    fn the_settings_decide_as_the_note_is_written() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        call.set(AfterCall::Nothing);
        assert!(!call.owes());

        call.set(AfterCall::BuiltInNote);
        assert!(call.owes());
        call.finalize();
        call.set(AfterCall::Nothing);
        assert_eq!(call.begin().err(), Some(RpcErrorCode::InvalidRequest));
        call.set(AfterCall::BuiltInNote);
        assert!(!call.is_owed(), "turning it back on brings none back");

        assert!(call.owes());
        call.set(AfterCall::Prompt(PromptId::new("gone").unwrap()));
        assert_eq!(call.begin().err(), Some(RpcErrorCode::PromptMissing));

        call.set(AfterCall::BuiltInNote);
        assert!(call.owes());
        call.patch(SettingsPatch {
            assistant_id: Some(AssistantId::Codex),
            ..SettingsPatch::default()
        });
        assert_eq!(call.begin().err(), Some(RpcErrorCode::AssistantChanged));
        assert!(call.is_owed(), "the person can still be told who gets it");
        call.patch(SettingsPatch {
            history_enabled: Some(false),
            ..SettingsPatch::default()
        });
        assert_eq!(call.begin().err(), Some(RpcErrorCode::InvalidRequest));
    }

    #[test]
    fn a_note_is_written_once_at_a_time_and_a_stop_finds_it_however_early() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        let join = || call.notes.join(&call.session).map_err(|error| error.code);
        assert!(call.owes());
        call.finalize();
        assert_eq!(join(), Err(RpcErrorCode::SessionChanged));
        let job = call.job();
        assert_eq!(call.begin().err(), Some(RpcErrorCode::Busy));
        call.notes.began(&call.session, Ticket(7));
        assert!(matches!(call.begin(), Ok(NoteStart::Before(Ticket(7)))));
        assert_eq!(join(), Ok(Ticket(7)));
        assert_eq!(
            call.notes.owed().unwrap()[0].writing,
            Some((Ticket(7), AssistantId::DEFAULT))
        );
        call.notes.cancel(&call.session).unwrap();
        assert!(!call.is_owed());
        drop(job);

        assert!(call.owes());
        let job = call.job();
        call.notes.cancel(&call.session).unwrap();
        call.execute(job, CancellationToken::new());
        assert_eq!(call.results(), [""; 0], "nothing was sent");
    }

    #[test]
    fn a_run_can_be_joined_as_soon_as_it_is_admitted() {
        // One thread, which is taken, so the run is admitted and never starts.
        let tokio = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        tokio.block_on(async {
            let (release, released) = std::sync::mpsc::channel::<()>();
            let taken = tokio::task::spawn_blocking(move || released.recv());
            let home = tempfile::tempdir().unwrap();
            let call = replying(home.path());
            call.finalize();
            let job = call.built_in_note();
            let (handle, actor) = crate::daemon::chat::channel(Arc::new(call.chat));
            let shutdown = CancellationToken::new();
            let actor = tokio::spawn(actor.run(shutdown.clone()));

            let ticket = handle.run_prompt(job).await.unwrap();

            let running = call.notes.lock()[&call.session].join();
            assert_eq!(running.map_err(|error| error.code), Ok(ticket));
            release.send(()).unwrap();
            taken.await.unwrap().unwrap();
            shutdown.cancel();
            actor.await.unwrap();
        });
    }

    #[test]
    fn a_note_cancelled_while_it_is_written_is_never_saved() {
        let home = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let call = ended(
            home.path(),
            runtime_with(home.path(), logging_assistants(&log)),
        );
        assert!(call.owes());
        call.finalize();
        let (notes, session) = (Arc::clone(&call.notes), call.session.clone());
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            notes.cancel(&session).unwrap();
        }));

        call.write();

        assert_eq!(call.results(), [""; 0]);
        assert!(!call.is_owed());
    }

    #[test]
    fn built_in_note_runs_on_any_call_whatever_the_settings_say() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        call.finalize();
        call.set(AfterCall::Nothing);
        for _ in 0..2 {
            let job = call.built_in_note();
            call.set(AfterCall::Nothing);
            call.notes.follow_settings().unwrap();
            call.execute(job, CancellationToken::new());
        }
        assert_eq!(call.results(), ["Note", "Note"]);

        call.patch(SettingsPatch {
            history_enabled: Some(false),
            ..SettingsPatch::default()
        });
        call.execute(call.built_in_note(), CancellationToken::new());
        let mut kinds = std::iter::from_fn(|| {
            let wait = std::time::Duration::from_secs(5);
            Some(call.stages.recv_timeout(wait).ok()?.kind)
        });
        let replies = kinds
            .by_ref()
            .filter(|kind| matches!(kind, ChatStageKind::Replied(_)));
        assert_eq!(replies.take(3).count(), 3, "it answers whoever asked");
        assert_eq!(call.results().len(), 2, "history is off");
    }

    #[test]
    fn built_in_note_never_answers_for_another_prompt() {
        use aria_settings::{Prompt, PromptKind, Prompts};
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        let id = PromptId::new("recap").unwrap();
        let file = home.path().join("recap.md");
        std::fs::write(&file, "Recap it.").unwrap();
        let kind = PromptKind::Compose;
        let prompt = Prompt::new(id.clone(), "Recap".to_owned(), kind, file, true, None);
        call.patch(SettingsPatch {
            prompts: Some(Prompts::new(vec![prompt.unwrap()]).unwrap()),
            transcription_after_call: Some(AfterCall::Prompt(id)),
            ..SettingsPatch::default()
        });
        assert!(call.owes());
        call.finalize();

        let recap = call.job();
        call.notes.began(&call.session, Ticket(7));
        assert_eq!(call.ask().err(), Some(RpcErrorCode::Busy));
        drop(recap);

        let built_in_note = call.built_in_note();
        call.notes.began(&call.session, Ticket(8));
        assert!(matches!(call.ask(), Ok(NoteStart::Before(Ticket(8)))));
        assert_eq!(call.begin().err(), Some(RpcErrorCode::Busy));
        let joined = call.notes.join(&call.session);
        assert!(joined.is_err(), "no note is being written");
        assert_eq!(call.notes.owed().unwrap()[0].writing, None);
        call.execute(built_in_note, CancellationToken::new());
        assert_eq!(call.results(), ["Note"]);
        assert!(call.is_owed(), "Recap is still to come");

        call.write();
        assert_eq!(call.results().len(), 2);
        assert!(!call.is_owed());
    }

    #[test]
    fn built_in_note_waits_for_the_final_text_and_leaves_the_owed_one() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        assert!(call.owes());

        assert_eq!(call.ask().err(), Some(RpcErrorCode::Busy));
        assert!(call.is_owed());

        call.finalize();
        assert!(matches!(call.ask(), Ok(NoteStart::Now(_))));
        assert!(
            matches!(call.begin(), Ok(NoteStart::Now(_))),
            "nobody ran it"
        );
    }

    #[test]
    fn built_in_note_takes_the_place_of_the_owed_one() {
        let home = tempfile::tempdir().unwrap();
        let call = replying(home.path());
        for has_failed in [false, true] {
            assert!(call.owes());
            call.finalize();
            if has_failed {
                let folder = call.notes.folder().unwrap();
                folder.note_tried(&call.session).unwrap();
            }
            let job = call.built_in_note();
            assert_eq!(call.begin().err(), Some(RpcErrorCode::Busy));
            call.notes.began(&call.session, Ticket(7));
            assert!(matches!(call.begin(), Ok(NoteStart::Before(Ticket(7)))));
            assert!(matches!(call.ask(), Ok(NoteStart::Before(Ticket(7)))));
            call.execute(job, CancellationToken::new());

            assert!(!call.is_owed());
            assert_eq!(call.begin().err(), Some(RpcErrorCode::SessionChanged));
        }
        assert_eq!(call.results(), ["Note", "Note"]);
    }

    #[test]
    fn a_note_never_reads_another_call_with_the_same_number() {
        let home = tempfile::tempdir().unwrap();
        let session = {
            let call = replying(home.path());
            assert!(call.owes());
            call.finalize();
            call.session
        };
        std::fs::remove_dir_all(home.path().join(".aria/history")).unwrap();
        let call = replying(home.path());
        assert_ne!(call.session, session);

        let begun = call
            .notes
            .begin(&session, AssistantId::DEFAULT, &call.chat)
            .map_err(|failure| failure.code);
        assert_eq!(begun.err(), Some(RpcErrorCode::SessionChanged));
        assert!(!call.is_owed(), "it names no entry of another call");
    }
}
