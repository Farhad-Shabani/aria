mod yours;

use std::os::unix::fs::PermissionsExt;

use aria_kit::audio::canonical_samples;

use super::audio::{Batch, Cause, Missing, Piece};
use super::*;
use crate::history::{HistoryEntry, HistoryQuery};
use crate::speaker::{Label, SpeakerName};
use crate::system_transcription::{Kept, Side};

const SECOND: u64 = canonical_samples(Duration::from_secs(1));

struct Home {
    directory: tempfile::TempDir,
    history: Arc<Store>,
}

impl Home {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let history = Store::open(&directory.path().join("history"), &AtRest::for_tests()).unwrap();
        Self { directory, history }
    }

    fn restarted(self) -> Self {
        let Self { directory, history } = self;
        drop(history);
        let history = Store::open(&directory.path().join("history"), &AtRest::for_tests()).unwrap();
        Self { directory, history }
    }

    fn folder(&self) -> Arc<SessionsFolder> {
        SessionsFolder::open(self.directory.path(), Arc::new(AtRest::for_tests())).unwrap()
    }

    fn entries(&self) -> Vec<HistoryEntry> {
        self.history
            .list(&HistoryQuery {
                section: None,
                query: String::new(),
                before_id: None,
                limit: 10,
                collapse_chats: false,
            })
            .unwrap()
            .entries
    }

    fn written(&self, save: SaveHistory, text: &str) -> (Kept, PathBuf, TranscriptSaving) {
        let (sink, kept) = TranscriptFolders::at(self.directory.path())
            .start(None, Some(Arc::clone(&self.history)), save)
            .unwrap();
        drop(sink);
        let path = kept.path().to_path_buf();
        fs::write(&path, text).unwrap();
        let saving = kept.saving();
        (kept, path, saving)
    }

    /// A session that recorded two seconds, wrote `text`, and ended whole.
    fn ended(
        &self,
        folder: &Arc<SessionsFolder>,
        save: SaveHistory,
        retention: AudioRetention,
        text: &str,
    ) -> (SessionId, PathBuf) {
        let (kept, path, saving) = self.written(save, text);
        let session = recorded(folder, &path, saving, retention);
        let session_id = session.claim.session_id.clone();
        if let Kept::History { id, .. } = kept {
            self.history.finish_transcript(id, 2_000, None).unwrap();
        }
        session.end(SessionEnd::Whole(path.clone(), lines_of(&path)));
        (session_id, path)
    }

    /// Leaves what a crash does: a row that still records, and its audio.
    fn crashed(&self, save: SaveHistory, text: &str) -> (SessionId, PathBuf) {
        let (_, path, saving) = self.written(save, text);
        let folder = self.folder();
        let mut session = folder
            .begin(&path, saving, AudioRetention::OneDay, &Language::Automatic)
            .unwrap();
        let file = session.file.as_mut().unwrap();
        file.save(&theirs(heard(2))).unwrap();
        session.has_ended = true;
        (session.claim.session_id.clone(), path)
    }
}

fn theirs(pieces: Vec<Piece>) -> Batch {
    Batch {
        theirs: pieces,
        ..Batch::default()
    }
}

fn line(from: u64, text: &str) -> HeardLine {
    HeardLine {
        side: Side::Theirs,
        from: Duration::from_secs(from),
        to: Duration::from_secs(from + 1),
        label: None,
        text: text.to_owned(),
        is_timed: true,
        has_audio: true,
        is_live: false,
    }
}

fn lines_of(path: &Path) -> Vec<HeardLine> {
    let text = fs::read_to_string(path).unwrap();
    vec![line(1, text.trim_start_matches("[00:00:01] ").trim_end())]
}

fn heard(seconds: u64) -> Vec<Piece> {
    (0..seconds)
        .map(|index| Piece::Audio {
            at: index * SECOND,
            samples: vec![1_000; SECOND as usize],
        })
        .collect()
}

fn recorded(
    folder: &Arc<SessionsFolder>,
    path: &Path,
    saving: TranscriptSaving,
    retention: AudioRetention,
) -> RecordedSession {
    let mut session = folder
        .begin(path, saving, retention, &Language::Automatic)
        .unwrap();
    let (capture, mut recording) = SystemAudioCapture::spawn_with(|mut writer, _| {
        writer.push(&vec![0.25; 2 * SECOND as usize]);
        writer.finish();
        Ok(())
    })
    .unwrap();
    session.record(&capture, &mut recording).unwrap();
    session
}

fn states(folder: &SessionsFolder, history: &Store) -> Vec<SavedState> {
    folder
        .saved(Some(history))
        .unwrap()
        .iter()
        .map(|session| session.state)
        .collect()
}

/// Drops each entry whose file is gone, as when nothing can restore it.
fn without_sessions(home: &Home) {
    home.history.maintenance(Some(&HashSet::new())).unwrap();
}

/// What the daemon does each minute.
fn sweep_all(home: &Home, folder: &Arc<SessionsFolder>) {
    let restorable = folder.restorable().unwrap();
    home.history.maintenance(Some(&restorable)).unwrap();
    sweep(home, folder);
}

fn row(folder: &SessionsFolder, session_id: &SessionId) -> Option<Session> {
    folder.catalog.get(session_id).unwrap()
}

fn set(folder: &SessionsFolder, session_id: &SessionId, change: &str) {
    folder.catalog.change_for_tests(session_id, change);
}

fn sweep(home: &Home, folder: &Arc<SessionsFolder>) {
    folder
        .sweep(Some((&home.history, SaveHistory::On)))
        .unwrap();
}

/// Gives a session its final pass, which hears `text` one second in.
fn improve(
    home: &Home,
    folder: &Arc<SessionsFolder>,
    session_id: &SessionId,
    text: &str,
) -> Result<bool, SessionError> {
    folder.improve_by(session_id, &home.history, SaveHistory::On, |_, _| {
        Ok(whole_says(text))
    })
}

fn whole_says(text: &str) -> Heard {
    let words = whole::tests::said(1, text);
    let speakers = vec![None; words.len()];
    whole::tests::heard(words, speakers, Vec::new())
}

fn hello(home: &Home, folder: &Arc<SessionsFolder>) -> (SessionId, PathBuf) {
    home.ended(
        folder,
        SaveHistory::On,
        AudioRetention::OneDay,
        "[00:00:01] helo\n",
    )
}

#[test]
fn a_final_pass_replaces_the_live_text_in_its_file_and_entry() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
    drop(folder);
    let folder = home.folder();
    let transcript = folder.transcript(&session_id.0).unwrap();
    assert_eq!(
        transcript.final_pass,
        FinalPass::Waiting,
        "a restart keeps it"
    );

    improve(&home, &folder, &session_id, "Hello.").unwrap();

    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:01] Hello.\n");
    assert_eq!(home.entries()[0].text, "[00:00:01] Hello.\n");
    let transcript = folder.transcript(&session_id.0).unwrap();
    assert_eq!(transcript.final_pass, FinalPass::Done);
    assert!(!transcript.is_changed_outside);
    assert_eq!(folder.waiting().unwrap(), None);
}

#[test]
fn an_owed_note_goes_with_its_session_and_waits_for_the_final_text() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);
    let entry = home.entries()[0].id;
    assert!(folder.owe_note(&session_id.0, 7, Some("Zoom")).unwrap());
    assert!(matches!(
        folder.note_entry(&session_id.0, &home.history),
        Err(SessionError::Busy)
    ));
    improve(&home, &folder, &session_id, "hello").unwrap();
    assert_eq!(
        folder.note_entry(&session_id.0, &home.history).unwrap(),
        entry
    );
    drop(folder);

    let folder = home.folder();
    let owed = folder.owed_notes(&home.history).unwrap();
    assert_eq!(
        (
            owed[0].session_id.as_str(),
            owed[0].entry,
            owed[0].call.as_deref()
        ),
        (session_id.0.as_str(), entry, Some("Zoom")),
        "the next daemon knows it"
    );
    folder.note_tried(&session_id.0).unwrap();
    assert!(folder.owed_notes(&home.history).unwrap().is_empty());
    assert_eq!(
        folder.note_entry(&session_id.0, &home.history).unwrap(),
        entry
    );

    // Restored, it has an entry of another number.
    fs::remove_file(&path).unwrap();
    without_sessions(&home);
    assert!(matches!(
        folder.note_entry(&session_id.0, &home.history),
        Err(SessionError::Busy)
    ));
    folder
        .restore(&session_id.0, &home.history, SaveHistory::On)
        .unwrap();
    let restored = home.entries()[0].id;
    assert_ne!(restored, entry);
    let found = folder.note_entry(&session_id.0, &home.history);
    assert_eq!(found.unwrap(), restored);

    folder.delete(&session_id.0, &home.history).unwrap();
    assert!(matches!(
        folder.note_entry(&session_id.0, &home.history),
        Err(SessionError::Missing)
    ));
    assert!(!folder.owe_note(&session_id.0, 7, None).unwrap());
}

#[test]
fn a_name_given_during_the_final_pass_is_in_its_result() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = conversation(&home, &folder);
    let maya = Label::Enrolled(SpeakerName::new("Maya").unwrap());

    folder
        .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
            let transcript = folder.transcript(&session_id.0).unwrap();
            assert_eq!(transcript.final_pass, FinalPass::Running);
            rename(&home, &folder, &session_id, "Alex")?;
            Ok(whole::tests::both(
                whole::tests::side(&[
                    (0, Some(Label::Anonymous(1)), "One."),
                    (1, Some(maya), "Two."),
                ]),
                whole::tests::side(&[]),
            ))
        })
        .unwrap();

    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[00:00:00] Alex: One.\n\n[00:00:01] Maya: Two.\n"
    );
}

#[test]
fn a_failed_final_pass_leaves_the_live_text_and_can_run_again() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = home.ended(
        &folder,
        SaveHistory::On,
        AudioRetention::UntilFinal,
        "[00:00:01] helo\n",
    );

    let failed = folder.improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
        Err(SessionError::SpeakerModel)
    });

    assert!(matches!(failed, Err(SessionError::SpeakerModel)));
    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:01] helo\n");
    assert!(folder.audio_path(&session_id).exists());
    assert_eq!(states(&folder, &home.history), [SavedState::PassFailed]);
    assert_eq!(folder.waiting().unwrap(), None);
    folder.retry_pass(&session_id.0).unwrap();
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
    improve(&home, &folder, &session_id, "Hello.").unwrap();
    assert!(states(&folder, &home.history).is_empty());
}

#[test]
fn a_final_pass_called_off_waits_for_its_next_turn() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);

    let ran = folder
        .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
            Err(SessionError::CalledOff)
        })
        .unwrap();
    assert!(!ran);
    folder.works().is_clearing = true;
    assert!(!improve(&home, &folder, &session_id, "Hello.").unwrap());
    folder.works().is_clearing = false;

    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:01] helo\n");
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
    assert!(improve(&home, &folder, &session_id, "Hello.").unwrap());
}

#[test]
fn a_final_pass_never_writes_over_a_file_changed_outside_aria() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);
    fs::write(&path, "my own notes").unwrap();

    improve(&home, &folder, &session_id, "Hello.").unwrap();

    assert_eq!(fs::read_to_string(&path).unwrap(), "my own notes");
    let transcript = folder.transcript(&session_id.0).unwrap();
    assert!(transcript.is_changed_outside);
    assert_eq!(transcript.final_pass, FinalPass::Done);
}

#[test]
fn a_final_pass_that_hears_nothing_leaves_every_line() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = conversation(&home, &folder);
    rename(&home, &folder, &session_id, "Alex").unwrap();
    let before = folder.transcript(&session_id.0).unwrap().document;

    improve(&home, &folder, &session_id, "").unwrap();

    let after = folder.transcript(&session_id.0).unwrap();
    assert_eq!(after.document, before);
    assert_eq!(after.final_pass, FinalPass::Done);
}

#[test]
fn a_final_pass_never_brings_a_removed_transcript_back() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);

    folder
        .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
            fs::remove_file(&path).unwrap();
            Ok(whole_says("Hello."))
        })
        .unwrap();

    assert!(!path.exists());
    assert_eq!(states(&folder, &home.history), [SavedState::Missing]);
}

#[test]
fn a_final_pass_that_panics_fails_only_its_own_session() {
    let home = Home::new();
    let folder = home.folder();
    let (broken, _) = hello(&home, &folder);
    let (next, _) = hello(&home, &folder);

    let failed = folder.improve_by(&broken, &home.history, SaveHistory::On, |_, _| {
        panic!("an engine broke")
    });

    assert!(matches!(failed, Err(SessionError::Panicked)));
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, next);
}

#[test]
fn a_session_whose_final_pass_never_ran_is_shown_before_its_audio_goes() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = hello(&home, &folder);
    assert!(states(&folder, &home.history).is_empty());
    let (tell, changes) = mpsc::channel();
    folder.tells_changes(move |id| tell.send(id.map(str::to_owned)).unwrap());
    let notice = now_ms();
    let due = notice + NOTICE_MS;
    set(&folder, &session_id, &format!("due={due}"));
    let sweep_at = |now| {
        folder
            .sweep_at(Some((&home.history, SaveHistory::On)), now)
            .unwrap();
    };
    sweep_at(notice - 1);
    assert!(changes.try_recv().is_err());
    sweep_at(notice);
    assert_eq!(
        changes.try_recv().unwrap().as_deref(),
        Some(session_id.as_str())
    );
    sweep_at(notice + 1);
    assert!(changes.try_recv().is_err());
    assert_eq!(states(&folder, &home.history), [SavedState::PassFailed]);

    folder
        .deadlines_seen(std::slice::from_ref(&session_id.0))
        .unwrap();
    let expires = row(&folder, &session_id).unwrap().warned_at_ms.unwrap() + NOTICE_MS;
    sweep_at(expires - 1);
    assert!(folder.audio_path(&session_id).exists());
    assert!(changes.try_recv().is_err());
    sweep_at(expires);

    assert!(!folder.audio_path(&session_id).exists());
    assert!(states(&folder, &home.history).is_empty());
}

#[test]
fn the_oldest_waiting_session_yields_while_words_are_being_erased() {
    let home = Home::new();
    let folder = home.folder();
    let (first, _) = hello(&home, &folder);
    let (next, _) = hello(&home, &folder);
    set(&folder, &first, "started=1");
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, first);

    folder
        .catalog
        .start_erasing_yours(&first, std::slice::from_ref(&(0..SECOND)), true)
        .unwrap();

    assert_eq!(folder.waiting().unwrap().unwrap().session_id, next);
}

#[test]
fn sweeps_report_only_the_session_that_changed() {
    let home = Home::new();
    let folder = home.folder();
    let (waiting, path) = hello(&home, &folder);
    let (failed, _) = hello(&home, &folder);
    folder.catalog.pass_failed(&failed).unwrap();
    let (tell, changes) = mpsc::channel();
    folder.tells_changes(move |id| tell.send(id.map(str::to_owned)).unwrap());

    sweep(&home, &folder);
    sweep(&home, &folder);
    assert!(changes.try_recv().is_err());

    fs::remove_file(path).unwrap();
    sweep(&home, &folder);
    assert_eq!(changes.try_recv().unwrap(), Some(waiting.0));
    set(&folder, &failed, "due=1,warned=1");
    sweep(&home, &folder);
    assert_eq!(changes.try_recv().unwrap(), Some(failed.0));
    sweep(&home, &folder);
    assert!(changes.try_recv().is_err());
}

#[test]
fn expired_audio_waits_for_its_final_pass_to_stop() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);
    let (other, _) = hello(&home, &folder);
    let audio = folder.audio_path(&session_id);

    thread::scope(|scope| {
        let (started, starting) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (folder, home, session_id) = (&folder, &home, &session_id);
        let pass = scope.spawn(move || {
            folder.improve_by(session_id, &home.history, SaveHistory::On, |_, cancel| {
                started.send(cancel.clone()).unwrap();
                released.recv().unwrap();
                Ok(whole_says("Hello."))
            })
        });
        let cancel = starting.recv().unwrap();
        set(folder, &other, "due=1,warned=1");
        set(folder, session_id, "due=1");
        folder
            .deadlines_seen(std::slice::from_ref(&session_id.0))
            .unwrap();
        sweep(home, folder);
        assert!(!folder.audio_path(&other).exists());
        assert!(!cancel.is_cancelled());

        set(folder, session_id, "warned=1");
        let sweeping = scope.spawn(move || sweep(home, folder));
        while !cancel.is_cancelled() && !sweeping.is_finished() {
            thread::yield_now();
        }
        assert!(cancel.is_cancelled());
        assert!(audio.exists());
        release.send(()).unwrap();
        assert!(!pass.join().unwrap().unwrap());
        sweeping.join().unwrap();
    });

    assert!(!audio.exists());
    assert_eq!(folder.waiting().unwrap(), None);
    assert_eq!(fs::read_to_string(path).unwrap(), "[00:00:01] helo\n");
}

#[test]
fn trying_a_final_pass_again_gives_its_audio_time() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = hello(&home, &folder);
    set(&folder, &session_id, "pass=2,due=1,warned=1");

    folder.retry_pass(&session_id.0).unwrap();
    sweep(&home, &folder);

    assert!(folder.audio_path(&session_id).exists());
}

#[test]
fn a_final_pass_uses_the_language_its_session_started_with() {
    for language in ["ja".parse().unwrap(), Language::Automatic] {
        let home = Home::new();
        let folder = home.folder();
        for interrupted in [false, true] {
            let (_, path, saving) = home.written(SaveHistory::Off, "[00:00:01] hello\n");
            let mut session = folder
                .begin(&path, saving, AudioRetention::UntilFinal, &language)
                .unwrap();
            let id = session.claim.session_id.clone();
            let file = session.file.as_mut().unwrap();
            file.save(&theirs(heard(2))).unwrap();
            if interrupted {
                session.end(SessionEnd::CutShort);
                let finishing = folder.start_finishing(id.as_str()).unwrap();
                assert_eq!(finishing.language(), &language);
            } else {
                session.end(SessionEnd::Whole(path.clone(), lines_of(&path)));
                let waiting = folder.waiting().unwrap().unwrap();
                assert_eq!(waiting.session_id, id);
                assert_eq!(waiting.language(), &language);
            }
        }
    }
}

#[test]
fn a_whole_session_keeps_its_text_and_its_audio_a_day_past_its_final_pass() {
    let home = Home::new();
    let folder = home.folder();

    let (session_id, path) = home.ended(
        &folder,
        SaveHistory::On,
        AudioRetention::OneDay,
        "[00:00:01] hello\n",
    );

    let session = row(&folder, &session_id).unwrap();
    assert_eq!(session.state, State::Ended);
    assert_eq!(
        folder.catalog.text(&session_id).unwrap().as_deref(),
        Some("[00:00:01] hello\n")
    );
    let left = session.due_at_ms.unwrap() - now_ms();
    assert!(left > 6 * DAY_MS, "it waits for the final pass: {left}");
    let audio = folder.audio_path(&session_id);
    assert_eq!(
        audio.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Elsewhere the databases are plaintext.
    #[cfg(target_os = "macos")]
    assert!(!fs::read(&audio).unwrap().starts_with(b"SQLite format 3"));
    assert!(states(&folder, &home.history).is_empty());

    set(&folder, &session_id, "due=1");
    sweep(&home, &folder);
    assert!(audio.exists(), "nobody was warned that it goes");
    improve(&home, &folder, &session_id, "better").unwrap();
    let left = row(&folder, &session_id).unwrap().due_at_ms.unwrap() - now_ms();
    assert!((DAY_MS - 60_000..=DAY_MS).contains(&left), "{left}");
    set(&folder, &session_id, "due=1");
    sweep(&home, &folder);
    assert!(!audio.exists());
    assert!(path.exists());
    assert!(!row(&folder, &session_id).unwrap().has_audio);
}

#[test]
fn until_final_keeps_no_audio_and_with_transcript_keeps_it() {
    let home = Home::new();
    let folder = home.folder();

    let (gone, _) = home.ended(
        &folder,
        SaveHistory::On,
        AudioRetention::UntilFinal,
        "[00:00:01] a\n",
    );
    let (kept, _) = home.ended(
        &folder,
        SaveHistory::On,
        AudioRetention::WithTranscript,
        "[00:00:01] b\n",
    );

    assert!(folder.audio_path(&gone).exists());
    for session_id in [&gone, &kept] {
        improve(&home, &folder, session_id, "better").unwrap();
    }

    assert!(!folder.audio_path(&gone).exists());
    assert_eq!(row(&folder, &kept).unwrap().due_at_ms, None);
    assert!(folder.audio_path(&kept).exists());
}

#[test]
fn a_session_without_words_leaves_nothing() {
    let home = Home::new();
    let folder = home.folder();
    let (_, path, saving) = home.written(SaveHistory::Off, "");
    let session = recorded(&folder, &path, saving, AudioRetention::OneDay);
    let session_id = session.claim.session_id.clone();

    session.end(SessionEnd::Wordless);

    assert_eq!(row(&folder, &session_id), None);
    assert!(!folder.audio_path(&session_id).exists());
}

#[test]
fn a_session_whose_only_words_were_dropped_is_decided_by_its_final_pass() {
    for (save, is_heard) in [
        (SaveHistory::On, true),
        (SaveHistory::On, false),
        (SaveHistory::Off, true),
    ] {
        let home = Home::new();
        let folder = home.folder();
        let (kept, path, saving) = home.written(save, "");
        let session = recorded(&folder, &path, saving, AudioRetention::UntilFinal);
        let session_id = session.claim.session_id.clone();
        match kept {
            Kept::History { id, .. } => {
                home.history.finish_transcript(id, 2_000, None).unwrap();
            }
            Kept::HistoryOff(unsaved) | Kept::HistoryFull(unsaved) => {
                assert!(unsaved.finish().unwrap().is_none());
            }
            Kept::Output(_) => unreachable!("Aria named the file"),
        }

        session.end(SessionEnd::Undecided);

        assert!(!path.exists() && home.entries().is_empty());
        assert!(states(&folder, &home.history).is_empty());
        sweep(&home, &folder);
        assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
        folder
            .improve_by(&session_id, &home.history, save, |_, _| {
                Ok(whole_says(if is_heard { "Thank you." } else { "" }))
            })
            .unwrap();

        assert!(!folder.audio_path(&session_id).exists());
        assert_eq!(path.exists(), is_heard);
        assert_eq!(row(&folder, &session_id).is_some(), is_heard);
        let has_entry = is_heard && save == SaveHistory::On;
        assert_eq!(home.entries().len(), usize::from(has_entry));
        if is_heard {
            assert!(fs::read_to_string(&path).unwrap().contains("Thank you."));
        }
    }
}

#[test]
fn a_crash_leaves_a_session_to_finish_and_a_day_to_do_it() {
    let home = Home::new();
    let (session_id, path) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
    let home = home.restarted();

    let folder = home.folder();
    let shown = folder.saved(Some(&home.history)).unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].state, SavedState::Interrupted);
    assert_eq!(shown[0].duration_ms, 2_000);
    let due = shown[0].audio_due_at_ms.unwrap();
    assert!(due >= session_id.started_at_ms() + UNFINISHED_MS);

    // Long overdue, but nobody was told.
    set(&folder, &session_id, "due=1");
    folder.sweep(None).unwrap();
    assert!(row(&folder, &session_id).is_some());
    folder
        .deadlines_seen(std::slice::from_ref(&session_id.0))
        .unwrap();
    folder.sweep(None).unwrap();
    assert!(
        row(&folder, &session_id).is_some(),
        "the day has just begun"
    );

    set(&folder, &session_id, "warned=1");
    folder.sweep(None).unwrap();
    assert_eq!(row(&folder, &session_id), None);
    assert!(!folder.audio_path(&session_id).exists());
    assert!(path.exists(), "the words it wrote stay");
}

#[test]
fn a_finished_session_replaces_its_partial_transcript_once() {
    let home = Home::new();
    let (session_id, path) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
    let home = home.restarted();
    let entry = home.entries()[0].id;
    let folder = home.folder();
    assert!(
        folder.has_settled_text(&session_id.0).unwrap(),
        "nobody finishes it"
    );
    folder.owe_note(&session_id.0, entry, None).unwrap();
    let owed = folder.note_entry(&session_id.0, &home.history);
    assert!(owed.is_err(), "a note waits for the rest");
    let finishing = folder.start_finishing(&session_id.0).unwrap();
    assert!(matches!(
        folder.start_finishing(&session_id.0),
        Err(SessionError::Busy)
    ));
    assert!(!folder.has_settled_text(&session_id.0).unwrap());

    finishing
        .keep(&whole_says("whole"), &[], &home.history, SaveHistory::On)
        .unwrap();
    drop(finishing);

    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:01] whole\n");
    let entries = home.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].id, entries[0].complete), (entry, true));
    assert_eq!(entries[0].error, None);
    assert!(states(&folder, &home.history).is_empty());
}

#[test]
fn a_crash_before_the_finished_text_is_out_publishes_it_later() {
    let home = Home::new();
    let (session_id, path) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
    let home = home.restarted();
    let folder = home.folder();
    folder
        .catalog
        .end(
            &session_id,
            &Ended {
                duration_ms: 2_000,
                text: "[00:00:01] whole\n",
                due_at_ms: None,
                pass: Pass::Done,
                file: FinalFile::Waits {
                    holds: Some("[00:00:01] half\n"),
                },
                ended_at_ms: None,
                is_undecided: false,
            },
            &Document::new(&[line(1, "whole")]),
        )
        .unwrap();
    assert_eq!(states(&folder, &home.history), [SavedState::Finishing]);
    assert!(folder.unpublished().unwrap().contains(&path));

    sweep(&home, &folder);

    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:01] whole\n");
    assert!(!row(&folder, &session_id).unwrap().is_unpublished);
    assert!(folder.unpublished().unwrap().is_empty());
}

#[test]
fn a_session_deleted_while_it_finishes_stays_deleted() {
    let home = Home::new();
    let (session_id, path) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
    let home = home.restarted();
    let folder = home.folder();
    let finishing = folder.start_finishing(&session_id.0).unwrap();
    let cancel = finishing.cancel.clone();
    folder
        .catalog
        .set_removing(&session_id, Removing::Deleted)
        .unwrap();
    assert!(matches!(
        finishing.keep(&whole_says("whole"), &[], &home.history, SaveHistory::On),
        Err(SessionError::Missing)
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:01] half\n");
    let deleting = std::thread::spawn({
        let (folder, history, session_id) = (
            Arc::clone(&folder),
            Arc::clone(&home.history),
            session_id.0.clone(),
        );
        move || folder.delete(&session_id, &history)
    });
    while !cancel.is_cancelled() {
        std::thread::yield_now();
    }
    drop(finishing);

    deleting.join().unwrap().unwrap();

    assert_eq!(row(&folder, &session_id), None);
    assert!(!folder.audio_path(&session_id).exists());
    assert!(!path.exists());
    assert!(home.entries().is_empty());
}

#[test]
fn deleting_an_entry_deletes_its_audio_and_a_crash_only_delays_it() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (deleted, deleted_path) =
        home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    let id = home.entries()[0].id;
    let (cut_short, cut_short_path) =
        home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);

    let transcript = home.history.transcript_of(id).unwrap().unwrap();
    assert!(folder.delete_at(&transcript, &home.history, None).unwrap());
    folder
        .catalog
        .set_removing(&cut_short, Removing::Deleted)
        .unwrap();
    assert!(states(&folder, &home.history).is_empty());
    sweep(&home, &folder);

    assert!(home.entries().is_empty());
    for (session_id, path) in [(deleted, deleted_path), (cut_short, cut_short_path)] {
        assert_eq!(row(&folder, &session_id), None);
        assert!(!folder.audio_path(&session_id).exists());
        assert!(!path.exists());
    }
}

#[test]
fn a_transcript_removed_outside_aria_can_be_restored() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (session_id, path) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    fs::remove_file(&path).unwrap();
    without_sessions(&home);
    assert!(home.entries().is_empty());

    assert!(
        folder.saved(None).unwrap().is_empty(),
        "without history, nothing says what is gone"
    );
    assert_eq!(states(&folder, &home.history), [SavedState::Missing]);
    folder
        .restore(&session_id.0, &home.history, SaveHistory::On)
        .unwrap();

    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    let entries = home.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].created_at_ms, session_id.started_at_ms());
    assert!(states(&folder, &home.history).is_empty());
}

#[test]
fn a_restore_with_history_off_waits_with_the_unsaved_transcripts() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (session_id, path) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    fs::remove_file(&path).unwrap();
    without_sessions(&home);
    states(&folder, &home.history);

    folder
        .restore(&session_id.0, &home.history, SaveHistory::Off)
        .unwrap();

    let unsaved = home
        .directory
        .path()
        .join(".aria/unsaved")
        .join(session_id.transcript());
    assert_eq!(fs::read_to_string(&unsaved).unwrap(), text);
    assert!(!path.exists());
    assert!(folder.delete_at(&unsaved, &home.history, None).unwrap());
    assert!(!unsaved.exists());
    assert_eq!(row(&folder, &session_id), None);
}

#[test]
fn a_restore_a_crash_cut_short_leaves_one_file_that_a_delete_finds() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (session_id, path) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    home.history.delete(home.entries()[0].id).unwrap();
    let [saved, unsaved] = folder.transcripts_of(&session_id);
    folder.catalog.set_unpublished(&session_id, text).unwrap();
    fs::write(&path, text).unwrap();
    fs::write(&unsaved, text).unwrap();

    folder
        .sweep(Some((&home.history, SaveHistory::Off)))
        .unwrap();

    assert!(!saved.exists() && unsaved.exists());
    fs::write(&saved, text).unwrap();
    assert!(folder.delete_at(&unsaved, &home.history, None).unwrap());
    assert!(!saved.exists() && !unsaved.exists());
    assert_eq!(row(&folder, &session_id), None);
}

#[test]
fn a_discard_never_reaches_a_transcript_history_keeps() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (session_id, path) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    let [_, unsaved] = folder.transcripts_of(&session_id);

    assert!(!folder.delete_at(&unsaved, &home.history, None).unwrap());

    assert!(path.exists());
    assert!(row(&folder, &session_id).is_some());
}

#[test]
fn a_delete_after_the_audio_expired_still_deletes_the_transcript() {
    let home = Home::new();
    let (session_id, path) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
    let home = home.restarted();
    let folder = home.folder();
    folder.forget(&session_id).unwrap();
    assert!(!folder.delete_at(&path, &home.history, None).unwrap());

    folder.delete(&session_id.0, &home.history).unwrap();

    assert!(!path.exists());
    assert!(home.entries().is_empty());
}

#[test]
fn clearing_history_takes_its_sessions_and_leaves_the_unsaved_ones() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (cleared, _) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    let (unsaved, _) = home.ended(&folder, SaveHistory::Off, AudioRetention::OneDay, text);

    folder.clear(None, &home.history).unwrap();

    assert_eq!(row(&folder, &cleared), None);
    assert!(!folder.audio_path(&cleared).exists());
    assert!(row(&folder, &unsaved).is_some());
}

#[test]
fn a_clear_history_refuses_leaves_every_session() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (session_id, _) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    let _recording = home.written(SaveHistory::On, "");

    assert!(matches!(
        folder.clear(None, &home.history),
        Err(SessionError::History(HistoryError::Busy))
    ));

    assert_eq!(row(&folder, &session_id).unwrap().removing, Removing::No);
    assert!(folder.audio_path(&session_id).exists());
}

#[test]
fn a_clear_waits_for_a_session_whose_end_is_still_being_saved() {
    let home = Home::new();
    let folder = home.folder();
    let (kept, path, saving) = home.written(SaveHistory::On, "[00:00:01] hello\n");
    let session = recorded(&folder, &path, saving, AudioRetention::OneDay);
    let Kept::History { id, .. } = kept else {
        unreachable!("history is on")
    };
    // History let go of the session, and its audio is still being saved.
    home.history.finish_transcript(id, 2_000, None).unwrap();

    assert!(matches!(
        folder.clear(None, &home.history),
        Err(SessionError::Busy)
    ));

    session.end(SessionEnd::Whole(path.clone(), lines_of(&path)));
    folder.clear(None, &home.history).unwrap();
    assert!(folder.catalog.all().unwrap().is_empty());
    assert!(!path.exists());
}

#[test]
fn a_clear_a_crash_cut_short_goes_by_what_history_still_has() {
    let home = Home::new();
    let folder = home.folder();
    let text = "[00:00:01] hello\n";
    let (gone, gone_path) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    let id = home.entries()[0].id;
    let (left, left_path) = home.ended(&folder, SaveHistory::On, AudioRetention::OneDay, text);
    folder
        .catalog
        .set_all_removing(&[gone.clone(), left.clone()], Removing::Cleared)
        .unwrap();
    home.history.delete(id).unwrap();

    sweep(&home, &folder);

    assert_eq!(row(&folder, &gone), None);
    assert!(!folder.audio_path(&gone).exists() && !gone_path.exists());
    assert_eq!(row(&folder, &left).unwrap().removing, Removing::No);
    assert!(folder.audio_path(&left).exists() && left_path.exists());
}

#[test]
fn a_delete_waits_for_history_and_never_turns_into_an_expiry() {
    let home = Home::new();
    let (session_id, path) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
    let home = home.restarted();
    let folder = home.folder();
    set(&folder, &session_id, "removing=1,due=1,warned=1");

    set(&folder, &session_id, "removing=2");
    folder.sweep(None).unwrap();
    assert!(
        folder.audio_path(&session_id).exists(),
        "history may not have cleared it"
    );
    set(&folder, &session_id, "removing=1");
    folder.sweep(None).unwrap();

    assert!(!folder.audio_path(&session_id).exists());
    assert_eq!(
        row(&folder, &session_id).unwrap().removing,
        Removing::Deleted
    );
    sweep(&home, &folder);
    assert_eq!(row(&folder, &session_id), None);
    assert!(!path.exists());
}

#[test]
fn a_restore_keeps_what_the_person_wrote_into_the_file() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = home.ended(
        &folder,
        SaveHistory::On,
        AudioRetention::OneDay,
        "[00:00:01] hello\n",
    );
    fs::remove_file(&path).unwrap();
    without_sessions(&home);
    fs::write(&path, "[00:00:01] hello, edited\n").unwrap();

    folder
        .restore(&session_id.0, &home.history, SaveHistory::On)
        .unwrap();

    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[00:00:01] hello, edited\n"
    );
    assert_eq!(home.entries().len(), 1);
}

#[test]
fn an_end_that_cannot_read_its_transcript_keeps_the_audio() {
    let home = Home::new();
    let folder = home.folder();
    let (_, path, saving) = home.written(SaveHistory::Off, "[00:00:01] hello\n");
    let session = recorded(&folder, &path, saving, AudioRetention::UntilFinal);
    let session_id = session.claim.session_id.clone();
    fs::remove_file(&path).unwrap();

    session.end(SessionEnd::Whole(path, Vec::new()));

    assert_eq!(row(&folder, &session_id).unwrap().state, State::Interrupted);
    assert!(folder.audio_path(&session_id).exists());
}

#[test]
fn a_session_whose_end_was_never_saved_is_offered_after_a_sweep() {
    let home = Home::new();
    let (session_id, _) = home.crashed(SaveHistory::Off, "[00:00:01] half\n");
    let folder = home.folder();
    set(&folder, &session_id, "state=0");
    assert!(states(&folder, &home.history).is_empty());

    folder.sweep(None).unwrap();

    assert_eq!(states(&folder, &home.history), [SavedState::Interrupted]);
}

#[test]
fn a_damaged_catalog_is_replaced_and_goes_when_history_is_cleared() {
    let home = Home::new();
    let (session_id, _) = home.crashed(SaveHistory::Off, "[00:00:01] half\n");
    let directory = home.directory.path().join(DIRECTORY);
    let key = || Arc::new(AtRest::for_tests());
    let damaged = vec![7; fs::metadata(directory.join(catalog::FILE)).unwrap().len() as usize];
    fs::write(directory.join(catalog::FILE), &damaged).unwrap();

    let error = SessionsFolder::open(home.directory.path(), key())
        .err()
        .unwrap();
    assert!(error.is_damage(), "{error:?}");
    let folder =
        SessionsFolder::replace_damaged(home.directory.path(), key(), &home.history).unwrap();

    assert_eq!(states(&folder, &home.history), [SavedState::Interrupted]);
    assert_eq!(row(&folder, &session_id).unwrap().keeping, Keeping::Unsaved);
    let copy = directory.join(DAMAGED_CATALOG);
    folder
        .clear(Some(HistorySection::Dictation), &home.history)
        .unwrap();
    assert_eq!(fs::read(&copy).unwrap(), damaged);
    folder.clear(None, &home.history).unwrap();
    assert!(!copy.exists());
}

#[test]
fn a_catalog_of_another_version_is_refused_and_stays_as_it_is() {
    let home = Home::new();
    let folder = home.folder();
    hello(&home, &folder);
    folder
        .catalog
        .lock()
        .pragma_update(None, "user_version", 2)
        .unwrap();
    drop(folder);
    let directory = home.directory.path().join(DIRECTORY);
    let before = fs::read(directory.join(catalog::FILE)).unwrap();

    let directory_of = home.directory.path();
    let key = || Arc::new(AtRest::for_tests());
    for opened in [
        SessionsFolder::open(directory_of, key()),
        SessionsFolder::replace_damaged(directory_of, key(), &home.history),
    ] {
        let error = opened.err().unwrap();
        assert!(!error.is_damage(), "{error:?}");
    }

    assert_eq!(fs::read(directory.join(catalog::FILE)).unwrap(), before);
    assert!(!directory.join(DAMAGED_CATALOG).exists());
}

#[test]
fn a_recording_session_is_neither_deleted_nor_finished() {
    let home = Home::new();
    let folder = home.folder();
    let (_, path, saving) = home.written(SaveHistory::Off, "");
    let session = recorded(&folder, &path, saving, AudioRetention::OneDay);
    let session_id = session.claim.session_id.0.clone();

    assert!(matches!(
        folder.delete(&session_id, &home.history),
        Err(SessionError::Busy)
    ));
    assert!(matches!(
        folder.delete("../../settings", &home.history),
        Err(SessionError::InvalidId)
    ));
    drop(session);

    assert_eq!(states(&folder, &home.history), [SavedState::Interrupted]);
}

fn rename(
    home: &Home,
    folder: &Arc<SessionsFolder>,
    session_id: &SessionId,
    to: &str,
) -> Result<SessionTranscript, SessionError> {
    folder.rename_speaker(&session_id.0, 1, to, &home.history, SaveHistory::On)
}

fn rename_unwritten(folder: &SessionsFolder, session_id: &SessionId, to: &str) {
    let mut document = folder.catalog.document(session_id).unwrap().unwrap();
    document.rename_speaker(1, to).unwrap();
    folder.catalog.change(session_id, &document).unwrap();
}

#[test]
fn a_name_reaches_the_file_the_entry_and_the_next_daemon() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = conversation(&home, &folder);
    assert_eq!(
        folder.editable_at(&path).unwrap(),
        Some(session_id.0.clone())
    );

    let changed = rename(&home, &folder, &session_id, "Alex").unwrap();

    assert_eq!(changed.document.speakers()[0].name(), "Alex");
    let text = "[00:00:00] Alex: one\n\n[00:00:01] Maya: two\n";
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    assert_eq!(home.entries()[0].text, text);
    drop(folder);
    assert_eq!(home.folder().transcript(&session_id.0).unwrap(), changed);
}

#[test]
fn a_file_changed_outside_aria_is_never_written_over() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = conversation(&home, &folder);
    let changed = fs::read_to_string(&path).unwrap() + "\nmy own note\n";
    fs::write(&path, &changed).unwrap();

    assert!(folder.transcript(&session_id.0).unwrap().is_changed_outside);
    assert!(matches!(
        rename(&home, &folder, &session_id, "Alex"),
        Err(SessionError::FileChanged)
    ));

    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
}

#[test]
fn a_missing_transcript_without_its_final_pass_lets_its_audio_go() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);
    set(&folder, &session_id, "pass=2");
    fs::remove_file(&path).unwrap();

    sweep(&home, &folder);

    let left = row(&folder, &session_id).unwrap().due_at_ms.unwrap() - now_ms();
    assert!(left <= DAY_MS, "{left}");
}

#[test]
fn a_name_a_crash_cut_short_is_written_by_the_sweep() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = conversation(&home, &folder);
    rename_unwritten(&folder, &session_id, "Alex");
    assert!(!folder.transcript(&session_id.0).unwrap().is_changed_outside);

    sweep(&home, &folder);

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("[00:00:00] Alex: one\n"), "{text}");
}

/// A session of two seconds where two voices spoke, one of them enrolled.
fn conversation(home: &Home, folder: &Arc<SessionsFolder>) -> (SessionId, PathBuf) {
    let lines = vec![
        HeardLine {
            label: Some(Label::Anonymous(1)),
            ..line(0, "one")
        },
        HeardLine {
            label: Some(Label::Enrolled(SpeakerName::new("Maya").unwrap())),
            ..line(1, "two")
        },
    ];
    let text = Document::new(&lines).text();
    let (kept, path, saving) = home.written(SaveHistory::On, &text);
    let session = recorded(folder, &path, saving, AudioRetention::OneDay);
    let session_id = session.claim.session_id.clone();
    if let Kept::History { id, .. } = kept {
        home.history.finish_transcript(id, 2_000, None).unwrap();
    }
    session.end(SessionEnd::Whole(path.clone(), lines));
    (session_id, path)
}

#[test]
fn a_note_added_before_a_waiting_text_lands_is_kept() {
    for sweeps in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = conversation(&home, &folder);
        rename_unwritten(&folder, &session_id, "Alex");
        fs::write(&path, "my own note").unwrap();

        if sweeps {
            sweep(&home, &folder);
            assert!(folder.transcript(&session_id.0).unwrap().is_changed_outside);
        }
        assert!(matches!(
            rename(&home, &folder, &session_id, "Sam"),
            Err(SessionError::FileChanged)
        ));

        assert_eq!(fs::read_to_string(&path).unwrap(), "my own note");
    }
}

#[test]
fn a_line_whose_audio_was_not_saved_says_so() {
    let home = Home::new();
    let folder = home.folder();
    let lines = vec![line(0, "one"), line(1, "two")];
    let (_, path, saving) = home.written(SaveHistory::Off, &Document::new(&lines).text());
    let mut session = folder
        .begin(&path, saving, AudioRetention::OneDay, &Language::Automatic)
        .unwrap();
    let missing = Piece::Missing(Missing {
        span: SECOND..2 * SECOND,
        cause: Cause::NotSaved,
    });
    let [second, _] = <[Piece; 2]>::try_from(heard(2)).unwrap();
    let audio = session.file.as_mut().unwrap();
    audio.save(&theirs(vec![second, missing])).unwrap();
    let session_id = session.claim.session_id.clone();

    session.end(SessionEnd::Whole(path, lines));

    let transcript = folder.transcript(&session_id.0).unwrap();
    let has_audio: Vec<_> = transcript
        .document
        .lines()
        .iter()
        .map(|line| line.has_audio)
        .collect();
    assert_eq!(has_audio, [true, false]);
}

#[test]
fn a_deleted_session_leaves_no_line_or_speaker() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = conversation(&home, &folder);
    let left = || {
        folder
            .catalog
            .lock()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM lines) + (SELECT COUNT(*) FROM speakers)",
                [],
                |row| row.get::<_, u32>(0),
            )
            .unwrap()
    };
    assert_eq!(left(), 4);

    folder.delete(&session_id.0, &home.history).unwrap();

    assert_eq!(left(), 0);
    assert!(matches!(
        folder.transcript(&session_id.0),
        Err(SessionError::Missing)
    ));
}

#[test]
fn clearing_history_takes_the_sessions_whose_entry_is_already_gone() {
    let home = Home::new();
    let folder = home.folder();
    let (missing, path) = hello(&home, &folder);
    fs::remove_file(&path).unwrap();
    let (_, blank, saving) = home.written(SaveHistory::On, "");
    let session = recorded(&folder, &blank, saving, AudioRetention::OneDay);
    let interrupted = session.claim.session_id.clone();
    session.end(SessionEnd::CutShort);
    let (unsaved, _) = home.ended(
        &folder,
        SaveHistory::Off,
        AudioRetention::OneDay,
        "[00:00:01] mine\n",
    );
    drop(folder);
    let home = home.restarted();
    without_sessions(&home);
    assert!(home.entries().is_empty());
    let folder = home.folder();

    folder
        .clear(Some(HistorySection::Dictation), &home.history)
        .unwrap();
    assert!(row(&folder, &missing).is_some() && row(&folder, &interrupted).is_some());
    folder.clear(None, &home.history).unwrap();

    assert_eq!(row(&folder, &missing), None);
    assert_eq!(row(&folder, &interrupted), None);
    assert!(!folder.audio_path(&missing).exists() && !folder.audio_path(&interrupted).exists());
    assert!(row(&folder, &unsaved).is_some());
}

#[test]
fn whatever_the_person_deletes_takes_the_damaged_catalog_along() {
    let home = Home::new();
    let folder = home.folder();
    let copy = home.directory.path().join(DIRECTORY).join(DAMAGED_CATALOG);
    type Delete = fn(&Home, &Arc<SessionsFolder>, &SessionId, &Path);
    let deletions: [Delete; 3] = [
        |home, folder, session_id, _| folder.delete(&session_id.0, &home.history).unwrap(),
        |home, folder, _, path| assert!(folder.delete_at(path, &home.history, None).unwrap()),
        |home, folder, session_id, _| {
            folder
                .erase_yours(&session_id.0, 0..SECOND, &home.history, SaveHistory::On)
                .unwrap();
        },
    ];
    for delete in deletions {
        let (session_id, path) = hello(&home, &folder);
        fs::write(&copy, "words").unwrap();

        delete(&home, &folder, &session_id, &path);

        assert!(!copy.exists());
    }
}

#[test]
fn a_delete_and_a_clear_wait_for_the_final_pass_which_then_writes_nothing() {
    for clears in [false, true] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = hello(&home, &folder);
        let (started, starting) = mpsc::channel();
        let (let_go, letting_go) = mpsc::channel();

        std::thread::scope(|scope| {
            let (folder, home, session_id) = (&folder, &home, &session_id);
            let pass = scope.spawn(move || {
                folder.improve_by(session_id, &home.history, SaveHistory::On, |_, cancel| {
                    started.send(()).unwrap();
                    while !cancel.is_cancelled() {
                        std::thread::yield_now();
                    }
                    let _ = letting_go.recv_timeout(Duration::from_secs(5));
                    Ok(whole_says("Hello."))
                })
            });
            starting.recv().unwrap();
            let deletion = scope.spawn(move || match clears {
                true => folder.clear(None, &home.history).map(drop),
                false => folder.delete(&session_id.0, &home.history),
            });
            std::thread::sleep(Duration::from_millis(200));
            assert!(!deletion.is_finished(), "clears: {clears}");
            let_go.send(()).unwrap();
            deletion.join().unwrap().unwrap();
            assert!(!pass.join().unwrap().unwrap());
        });

        assert_eq!(row(&folder, &session_id), None);
        assert!(!path.exists());
        assert!(home.entries().is_empty());
    }
}

#[test]
fn a_crash_before_a_recording_has_tables_leaves_no_session() {
    for (contents, is_kept) in [(vec![], false), (vec![7; 8_192], true)] {
        let home = Home::new();
        let (session_id, _) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
        let folder = home.folder();
        let audio = folder.audio_path(&session_id);
        set(&folder, &session_id, "state=0");
        drop(folder);
        fs::write(&audio, contents).unwrap();

        let folder = home.folder();

        assert_eq!(row(&folder, &session_id).is_some(), is_kept);
        assert_eq!(audio.exists(), is_kept);
    }
}

#[test]
fn a_delete_calls_off_a_finish_that_began_while_it_waited() {
    let home = Home::new();
    let (session_id, _) = home.crashed(SaveHistory::On, "[00:00:01] half\n");
    let home = home.restarted();
    let folder = home.folder();
    let claim = folder.claim(&session_id, Work::Changing).unwrap();

    std::thread::scope(|scope| {
        let deleting = scope.spawn(|| folder.delete(&session_id.0, &home.history));
        std::thread::sleep(Duration::from_millis(100));
        // A finish takes the session before the delete wakes.
        let cancel = CancelToken::new();
        let mut works = folder.works();
        let finishing = Work::Finishing(cancel.clone());
        works.under_way.insert(session_id.clone(), finishing);
        drop(works);
        folder.ended.notify_all();
        std::thread::sleep(Duration::from_millis(200));
        let is_called_off = cancel.is_cancelled();
        drop(claim);
        deleting.join().unwrap().unwrap();
        assert!(is_called_off);
    });
}

#[test]
fn a_file_removed_by_hand_stays_away_while_its_text_waits() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = conversation(&home, &folder);
    rename_unwritten(&folder, &session_id, "Alex");
    let entry = home.entries()[0].id;
    fs::remove_file(&path).unwrap();

    sweep_all(&home, &folder);

    assert!(!path.exists());
    assert_eq!(home.entries()[0].id, entry);
    assert_eq!(states(&folder, &home.history), [SavedState::Missing]);
    folder
        .restore(&session_id.0, &home.history, SaveHistory::On)
        .unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("[00:00:00] Alex: one\n"), "{text}");
}

#[test]
fn a_damaged_catalog_costs_a_finished_call_neither_its_names_nor_its_text() {
    // Without an entry, nothing says that a call ended well.
    for (save, has_failed) in [
        (SaveHistory::On, false),
        (SaveHistory::Off, true),
        (SaveHistory::On, true),
    ] {
        let home = Home::new();
        let folder = home.folder();
        let text = "[00:00:00] Alex: one\n";
        let (kept, path, saving) = home.written(save, text);
        let retention = match has_failed {
            true => AudioRetention::UntilFinal,
            false => AudioRetention::WithTranscript,
        };
        let session = recorded(&folder, &path, saving, retention);
        let session_id = session.claim.session_id.clone();
        if let Kept::History { id, .. } = kept {
            let failure = has_failed.then(|| {
                let code = aria_settings::rpc::RpcErrorCode::Internal;
                aria_settings::rpc::RpcFailure::new(code, "the engine failed")
            });
            home.history.finish_transcript(id, 2_000, failure).unwrap();
        }
        session.end(SessionEnd::Whole(path.clone(), Vec::new()));
        drop(folder);
        let catalog = home.directory.path().join(DIRECTORY).join(catalog::FILE);
        let length = fs::metadata(&catalog).unwrap().len() as usize;
        fs::write(&catalog, vec![7; length]).unwrap();

        let key = Arc::new(AtRest::for_tests());
        let folder =
            SessionsFolder::replace_damaged(home.directory.path(), key, &home.history).unwrap();

        sweep(&home, &folder);
        assert!(folder.audio_path(&session_id).exists());
        assert_eq!(folder.start_finishing(&session_id.0).is_ok(), has_failed);
        assert_eq!(folder.waiting().unwrap(), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        if !has_failed {
            assert!(states(&folder, &home.history).is_empty());
            assert_eq!(row(&folder, &session_id).unwrap().duration_ms, 2_000);
            fs::remove_file(&path).unwrap();
            folder.restore(&session_id.0, &home.history, save).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }
}

#[test]
fn a_discard_after_a_copy_takes_only_the_text_that_was_copied() {
    let home = Home::new();
    let folder = home.folder();
    let live = "[00:00:01] helo\n";
    let (session_id, path) = home.ended(&folder, SaveHistory::Off, AudioRetention::OneDay, live);
    let copy_of = |text: &str| {
        use sha2::Digest as _;
        CopiedText(sha2::Sha256::digest(text).into())
    };
    let discard = |copied| folder.delete_at(&path, &home.history, Some(&copied));
    improve(&home, &folder, &session_id, "Hello.").unwrap();

    assert!(matches!(
        discard(copy_of(live)),
        Err(SessionError::CopyOutdated)
    ));
    let better = fs::read_to_string(&path).unwrap();
    assert_eq!(better, "[00:00:01] Hello.\n");
    let waiting = "[00:00:01] Hello there.\n";
    folder
        .catalog
        .set_unpublished(&session_id, waiting)
        .unwrap();
    assert!(discard(copy_of(&better)).is_err(), "a newer text waits");
    sweep(&home, &folder);
    let written = fs::read_to_string(&path).unwrap();

    assert!(discard(copy_of(&written)).unwrap());
    assert!(!path.exists() && row(&folder, &session_id).is_none());
}

fn ask_about(home: &Home, mark: crate::history::TextMark) {
    use aria_settings::config::AssistantId;
    use aria_settings::{ChatKey, ChatName};
    home.history
        .save_ask(crate::history::NewAsk {
            slot: None,
            request: "When?",
            quote: None,
            transcript: Some(mark),
            reply: Some("Friday."),
            workdir: Path::new("/tmp"),
            resume: None,
            chat: Some(ChatKey {
                assistant_id: AssistantId::ClaudeCode,
                name: ChatName::new("plans").unwrap(),
            }),
            created_at_ms: now_ms(),
            duration_ms: 1,
            failure: None,
        })
        .unwrap();
}

/// A call with a title, a note that was written, one that is owed, and a chat.
fn call_with_more(home: &Home, folder: &Arc<SessionsFolder>) -> (SessionId, PathBuf, u64) {
    let (session_id, path) = conversation(home, folder);
    improve(home, folder, &session_id, "").unwrap();
    let entry = home.entries()[0].id;
    let title = crate::history::Title::new("Standup").unwrap();
    home.history.rename(entry, Some(&title)).unwrap();
    let mark = home.history.mark(entry);
    let saved = home.history.save_result(mark, "Note", "Ship.", 1);
    saved.unwrap();
    ask_about(home, mark);
    assert!(folder.owe_note(&session_id.0, entry, Some("Zoom")).unwrap());
    (session_id, path, entry)
}

fn has_all_of(home: &Home, entry: u64) -> bool {
    let kept = home.history.get(entry).unwrap();
    kept.title.is_some()
        && home.history.results(entry).unwrap().len() == 1
        && home.history.chat_about(entry).unwrap().is_some()
}

#[test]
fn a_moved_transcript_keeps_its_entry_until_it_is_restored_or_put_back() {
    for is_restored in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path, entry) = call_with_more(&home, &folder);
        let text = fs::read_to_string(&path).unwrap();
        let away = home.directory.path().join("away.txt");
        fs::rename(&path, &away).unwrap();
        drop(folder);
        // Opening history sweeps it too.
        let home = home.restarted();
        let folder = home.folder();

        sweep_all(&home, &folder);
        sweep_all(&home, &folder);

        assert!(has_all_of(&home, entry) && !path.exists());
        let shown = home.history.get(entry).unwrap();
        assert!(matches!(
            shown.content,
            crate::history::HistoryContent::SystemTranscription {
                read: Some(crate::history::TranscriptRead::Unavailable),
                ..
            }
        ));
        let missing = folder.saved(Some(&home.history)).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].state, SavedState::Missing);
        assert_eq!(missing[0].entry, Some(entry));
        assert!(folder.owed_notes(&home.history).unwrap().is_empty());
        assert!(matches!(
            folder.note_entry(&session_id.0, &home.history),
            Err(SessionError::Busy)
        ));

        if is_restored {
            folder
                .restore(&session_id.0, &home.history, SaveHistory::Off)
                .unwrap();
        } else {
            fs::rename(&away, &path).unwrap();
        }
        sweep_all(&home, &folder);

        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert!(has_all_of(&home, entry));
        assert!(states(&folder, &home.history).is_empty());
        assert_eq!(folder.owed_notes(&home.history).unwrap()[0].entry, entry);
        let owed = folder.note_entry(&session_id.0, &home.history);
        assert_eq!(owed.unwrap(), entry);
        assert!(!folder.transcript(&session_id.0).unwrap().is_changed_outside);
    }
}

#[test]
fn a_moved_transcript_goes_when_the_person_deletes_or_clears_it() {
    type Delete = fn(&Home, &Arc<SessionsFolder>, &SessionId, &Path);
    let deletions: [Delete; 3] = [
        |home, folder, session_id, _| folder.delete(&session_id.0, &home.history).unwrap(),
        |home, folder, _, path| assert!(folder.delete_at(path, &home.history, None).unwrap()),
        |home, folder, _, _| {
            folder.clear(None, &home.history).unwrap();
        },
    ];
    for delete in deletions {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path, entry) = call_with_more(&home, &folder);
        fs::remove_file(&path).unwrap();
        sweep_all(&home, &folder);
        assert!(has_all_of(&home, entry));

        delete(&home, &folder, &session_id, &path);

        assert!(home.history.get(entry).is_err());
        assert!(
            home.history
                .results(entry)
                .map_or(true, |left| left.is_empty())
        );
        assert!(home.entries().is_empty(), "its chat went too");
        assert_eq!(row(&folder, &session_id), None);
        assert!(!folder.audio_path(&session_id).exists());
    }
}

#[test]
fn a_crash_while_restoring_leaves_one_entry_with_all_it_had() {
    for is_written in [false, true] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path, entry) = call_with_more(&home, &folder);
        let text = folder.catalog.text(&session_id).unwrap().unwrap();
        fs::remove_file(&path).unwrap();
        sweep_all(&home, &folder);
        folder.catalog.set_unpublished(&session_id, &text).unwrap();
        if is_written {
            fs::write(&path, &text).unwrap();
        }
        drop(folder);

        let home = home.restarted();
        let folder = home.folder();
        sweep_all(&home, &folder);

        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert!(has_all_of(&home, entry));
        let transcripts = home.history.ended_transcript_paths().unwrap();
        assert_eq!(transcripts.len(), 1);
        assert!(states(&folder, &home.history).is_empty());
    }
}

#[test]
fn an_entry_whose_transcript_nothing_can_restore_goes_with_its_file() {
    let home = Home::new();
    let folder = home.folder();
    let (kept, path, _) = home.written(SaveHistory::On, "[00:00:01] hello\n");
    if let Kept::History { id, .. } = kept {
        home.history.finish_transcript(id, 2_000, None).unwrap();
    }
    fs::remove_file(&path).unwrap();

    sweep_all(&home, &folder);

    assert!(home.entries().is_empty());
}

#[test]
fn a_call_whose_file_is_away_stays_in_history_after_a_damaged_catalog() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = hello(&home, &folder);
    let entry = home.entries()[0].id;
    drop(folder);
    fs::remove_file(&path).unwrap();
    let catalog = home.directory.path().join(DIRECTORY).join(catalog::FILE);
    let length = fs::metadata(&catalog).unwrap().len() as usize;
    fs::write(&catalog, vec![7; length]).unwrap();

    let key = Arc::new(AtRest::for_tests());
    let folder =
        SessionsFolder::replace_damaged(home.directory.path(), key, &home.history).unwrap();
    sweep_all(&home, &folder);

    let adopted = row(&folder, &session_id).unwrap();
    assert_eq!((adopted.keeping, adopted.path), (Keeping::History, path));
    assert_eq!(home.entries()[0].id, entry);
}

#[test]
fn an_entry_without_a_session_keeps_what_was_made_of_it_past_its_file() {
    use crate::history::Title;
    type Make = fn(&Home, u64);
    let makes: [Make; 3] = [
        |home, entry| {
            let title = Title::new("Standup").unwrap();
            home.history.rename(entry, Some(&title)).unwrap();
        },
        |home, entry| {
            let mark = home.history.mark(entry);
            home.history.save_result(mark, "Polish", "x", 1).unwrap();
        },
        |home, entry| ask_about(home, home.history.mark(entry)),
    ];
    for make in makes {
        let home = Home::new();
        let folder = home.folder();
        let (kept, path, _) = home.written(SaveHistory::On, "[00:00:01] hello\n");
        let Kept::History { id, .. } = kept else {
            unreachable!("history is on");
        };
        home.history.finish_transcript(id, 2_000, None).unwrap();
        make(&home, id);
        fs::remove_file(&path).unwrap();

        sweep_all(&home, &folder);

        assert!(home.history.get(id).is_ok());
        assert!(states(&folder, &home.history).is_empty());
        home.history.delete(id).unwrap();
        assert!(home.entries().is_empty());
    }
}
