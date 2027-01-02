use aria_kit::audio::Recording;

use super::*;
use crate::system_transcription::search::TranscriptSearch;
use crate::system_transcription::tap::{Gap, GapKind, Gaps};
use whole::tests::{both, failed, side};

fn heard(reader: RecordingReader) -> crate::system_transcription::YourRecording {
    crate::system_transcription::YourRecording {
        reader,
        gaps: Gaps::default(),
    }
}

const SECRET: &str = "xylophone quartz";

fn yours(from: u64, text: &str) -> HeardLine {
    HeardLine {
        side: Side::Yours,
        ..line(from, text)
    }
}

fn anonymous(number: u32, line: HeardLine) -> HeardLine {
    HeardLine {
        label: Some(Label::Anonymous(number)),
        ..line
    }
}

fn you(line: HeardLine) -> HeardLine {
    let you = SpeakerName::new("You").unwrap();
    HeardLine {
        label: Some(Label::Enrolled(you)),
        ..line
    }
}

/// A session that records, with two seconds of both sides and `lines` in its
/// file.
fn recording(
    home: &Home,
    folder: &Arc<SessionsFolder>,
    lines: &[HeardLine],
) -> (Kept, RecordedSession, PathBuf) {
    let text = Document::new(lines).text();
    let (kept, path, saving) = home.written(SaveHistory::On, &text);
    let session = recorded(folder, &path, saving, AudioRetention::OneDay);
    let (reader, mut writer) = Recording::open();
    writer.push(&vec![0.5; 2 * SECOND as usize]);
    writer.finish();
    session.yours().unwrap().record(heard(reader));
    (kept, session, path)
}

fn end_entry(home: &Home, kept: &Kept, duration_ms: u64) {
    if let Kept::History { id, .. } = kept {
        home.history
            .finish_transcript(*id, duration_ms, None)
            .unwrap();
    }
}

fn ended(home: &Home, folder: &Arc<SessionsFolder>, lines: Vec<HeardLine>) -> (SessionId, PathBuf) {
    let (kept, session, path) = recording(home, folder, &lines);
    let session_id = session.claim.session_id.clone();
    end_entry(home, &kept, 2_000);
    session.end(SessionEnd::Whole(path.clone(), lines));
    (session_id, path)
}

fn call(home: &Home, folder: &Arc<SessionsFolder>) -> (SessionId, PathBuf) {
    let (session_id, path) = ended(
        home,
        folder,
        vec![
            anonymous(1, line(0, "hello")),
            you(yours(0, SECRET)),
            yours(1, "quartz too"),
            anonymous(1, line(1, "bye")),
        ],
    );
    rename(home, folder, &session_id, "Maya").unwrap();
    (session_id, path)
}

const THEIRS_LEFT: &str = "[00:00:00] Maya: hello\n\n[00:00:01] Maya: bye\n";

fn erase_all(home: &Home, folder: &Arc<SessionsFolder>, session_id: &SessionId) {
    folder
        .erase_yours(&session_id.0, audio::ALL, &home.history, SaveHistory::On)
        .unwrap();
}

fn finish(home: &Home, folder: &Arc<SessionsFolder>, session_id: &SessionId, heard: &Heard) {
    let audio = audio_of(folder, session_id);
    let unsaved = finish::unsaved_spans(&audio).unwrap();
    drop(audio);
    folder
        .start_finishing(&session_id.0)
        .unwrap()
        .keep(heard, &unsaved, &home.history, SaveHistory::On)
        .unwrap();
}

fn audio_of(folder: &SessionsFolder, session_id: &SessionId) -> AudioFile {
    AudioFile::open(&folder.audio_path(session_id), &folder.at_rest).unwrap()
}

/// Whether any page of the sessions database has `words`.
fn is_stored(folder: &SessionsFolder, words: &str) -> bool {
    let mut database = folder.catalog.lock();
    let pages = database.serialize("main").unwrap();
    pages
        .windows(words.len())
        .any(|bytes| bytes == words.as_bytes())
}

#[test]
fn your_erased_side_is_nowhere_and_the_other_keeps_its_name() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = call(&home, &folder);
    let search = TranscriptSearch::open(home.directory.path(), &AtRest::for_tests()).unwrap();
    let search = Arc::new(search);
    let paths = HashSet::from([path.clone()]);
    search.begin_look().look(&paths, || true).unwrap();
    assert_eq!(search.find("xylophone").unwrap(), paths);
    assert!(is_stored(&folder, SECRET));
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("] You: xylophone quartz\n"), "{text}");
    assert!(text.contains("] Your Microphone: quartz too\n"), "{text}");

    folder
        .rename_speaker(&session_id.0, 2, "Farhad", &home.history, SaveHistory::On)
        .unwrap();

    erase_all(&home, &folder, &session_id);

    let left = folder.transcript(&session_id.0).unwrap();
    assert_eq!(left.document.text(), THEIRS_LEFT);
    let speakers = left.document.speakers().iter();
    assert_eq!(speakers.map(Speaker::name).collect::<Vec<_>>(), ["Maya"]);
    assert!(!left.is_changed_outside);
    assert_eq!(left.final_pass, FinalPass::Waiting);
    assert_eq!(fs::read_to_string(&path).unwrap(), THEIRS_LEFT);
    assert_eq!(home.entries()[0].text, THEIRS_LEFT);
    let audio = audio_of(&folder, &session_id);
    assert_eq!(audio.saved_to(Side::Yours).unwrap(), 0);
    assert_eq!(audio.saved_to(Side::Theirs).unwrap(), 2 * SECOND);
    for words in ["xylophone", "quartz", "Your Microphone", "Farhad"] {
        assert!(!is_stored(&folder, words), "{words}");
    }
    search.begin_look().look(&paths, || true).unwrap();
    assert!(search.find("quartz").unwrap().is_empty());
    assert_eq!(search.find("hello").unwrap(), paths);
}

#[test]
fn a_long_erased_side_leaves_no_word_on_any_page() {
    let home = Home::new();
    let folder = home.folder();
    let lines = (0..400)
        .map(|at| match at % 3 {
            0 => line(at, "something they said that stays where it is"),
            _ => yours(
                at,
                &format!("{SECRET} {}", "and more ".repeat(at as usize % 40)),
            ),
        })
        .collect();
    let (session_id, _) = ended(&home, &folder, lines);

    erase_all(&home, &folder, &session_id);

    assert!(!is_stored(&folder, "xylophone"));
    assert!(is_stored(&folder, "something they said"));
}

#[test]
fn a_crash_at_any_step_of_erasing_your_side_only_delays_it() {
    for steps in 1..=5 {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = call(&home, &folder);
        let entry = home.entries()[0].id;
        home.history
            .save_result(home.history.mark(entry), "Summarize", "You said quartz.", 1)
            .unwrap();
        let document = folder.catalog.document(&session_id).unwrap().unwrap();
        let all = std::slice::from_ref(&audio::ALL);
        assert!(
            folder
                .catalog
                .start_erasing_yours(&session_id, all, false)
                .unwrap()
        );
        if steps >= 2 {
            folder.erase_your_audio(&session_id, all).unwrap();
        }
        if steps >= 3 {
            fs::write(&path, THEIRS_LEFT).unwrap();
        }
        if steps >= 4 {
            SessionsFolder::erase_quotes(&path, "", &home.history).unwrap();
        }
        if steps >= 5 {
            let left = document.without_yours_in(all);
            folder
                .catalog
                .erased(&session_id, &left, &left.text())
                .unwrap();
        }
        drop(folder);

        let home = home.restarted();
        let folder = home.folder();
        assert_eq!(folder.waiting().unwrap(), None, "a pass would decode it");
        // Without history the words can't go everywhere, so the mark stays.
        folder.sweep(None).unwrap();
        assert!(row(&folder, &session_id).unwrap().is_erasing_yours);
        sweep(&home, &folder);

        assert_eq!(fs::read_to_string(&path).unwrap(), THEIRS_LEFT);
        assert_eq!(home.entries()[0].text, THEIRS_LEFT, "after {steps} steps");
        assert!(home.history.results(entry).unwrap().is_empty());
        assert_eq!(
            audio_of(&folder, &session_id)
                .saved_to(Side::Yours)
                .unwrap(),
            0
        );
        assert!(!is_stored(&folder, "quartz"), "after {steps} steps");
        assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
        assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
    }
}

#[test]
fn erasing_your_side_calls_off_the_final_pass_that_has_it() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = call(&home, &folder);
    let (started, starting) = mpsc::channel();

    std::thread::scope(|scope| {
        let pass = scope.spawn(|| {
            folder.improve_by(&session_id, &home.history, SaveHistory::On, |_, cancel| {
                started.send(()).unwrap();
                while !cancel.is_cancelled() {
                    std::thread::yield_now();
                }
                Ok(both(
                    side(&[(0, None, "better")]),
                    side(&[(0, None, SECRET)]),
                ))
            })
        });
        starting.recv().unwrap();

        erase_all(&home, &folder, &session_id);
        pass.join().unwrap().unwrap();
    });

    assert_eq!(fs::read_to_string(&path).unwrap(), THEIRS_LEFT);
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
}

#[test]
fn a_session_where_only_you_spoke_goes_with_your_side() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = ended(&home, &folder, vec![you(yours(0, SECRET))]);

    erase_all(&home, &folder, &session_id);

    assert_eq!(row(&folder, &session_id), None);
    assert!(!path.exists() && !folder.audio_path(&session_id).exists());
    assert!(home.entries().is_empty());
}

#[test]
fn a_file_the_person_named_is_never_written_over_for_your_side() {
    let home = Home::new();
    let folder = home.folder();
    // One that was finished after a crash, and isn't out yet.
    let (session_id, path) = call(&home, &folder);
    let theirs_own = home.directory.path().join("meeting.txt");
    fs::copy(&path, &theirs_own).unwrap();
    let before = fs::read_to_string(&theirs_own).unwrap();
    let place = theirs_own.display();
    set(
        &folder,
        &session_id,
        &format!("keeping=2,unpublished=1,path=CAST('{place}' AS BLOB)"),
    );

    erase_all(&home, &folder, &session_id);

    assert_eq!(fs::read_to_string(&theirs_own).unwrap(), before);
    let [_, unsaved] = folder.transcripts_of(&session_id);
    assert_eq!(fs::read_to_string(unsaved).unwrap(), THEIRS_LEFT);
}

#[test]
fn a_side_that_fails_keeps_its_live_lines_and_can_be_tried_again() {
    let home = Home::new();
    let folder = home.folder();
    let lines = vec![line(0, "helo"), you(yours(1, "mine live"))];
    let (session_id, path) = ended(&home, &folder, lines);
    let better = || both(side(&[(0, None, "Hello.")]), side(&[(1, None, "Mine.")]));

    folder
        .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
            failed(better(), Side::Yours)
        })
        .unwrap();

    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[00:00:00] Hello.\n\n[00:00:01] You: mine live\n"
    );
    let transcript = folder.transcript(&session_id.0).unwrap();
    assert_eq!(transcript.final_pass, FinalPass::Failed);
    assert!(
        folder.has_settled_text(&session_id.0).unwrap(),
        "no pass follows"
    );
    let due = row(&folder, &session_id).unwrap().due_at_ms.unwrap() - now_ms();
    assert!(due > DAY_MS, "its audio waits for another try: {due}");
    folder.retry_pass(&session_id.0).unwrap();
    folder
        .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
            Ok(better())
        })
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[00:00:00] Hello.\n\n[00:00:01] Your Microphone: Mine.\n"
    );
}

#[test]
fn a_repeat_is_saved_and_never_shown() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = ended(&home, &folder, vec![line(0, "live")]);
    let echo = "one two three four five six";
    let heard = both(
        side(&[(0, None, echo)]),
        side(&[(0, None, echo), (9, None, "mine")]),
    );

    folder
        .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
            Ok(heard)
        })
        .unwrap();

    let hidden = "[00:00:00] one two three four five six\n\n[00:00:09] Your Microphone: mine\n";
    assert_eq!(fs::read_to_string(&path).unwrap(), hidden);
    assert_eq!(home.entries()[0].text, hidden);
    drop(folder);
    let folder = home.folder();
    let transcript = folder.transcript(&session_id.0).unwrap();
    let repeat = transcript
        .document
        .lines()
        .iter()
        .find(|line| line.is_repeat)
        .unwrap();
    assert_eq!((repeat.side, repeat.text.as_str()), (Side::Yours, echo));
}

fn played(audio: &AudioFile, side: Side) -> Vec<i16> {
    let mut played = Vec::new();
    audio
        .replay(side, |samples| {
            played.extend_from_slice(samples);
            true
        })
        .unwrap();
    played
}

#[test]
fn both_sides_stay_in_step_through_a_late_start_a_pause_and_a_dictation() {
    let home = Home::new();
    let folder = home.folder();
    let (_, path, saving) = home.written(SaveHistory::Off, "[00:00:00] one\n");
    let mut session = folder
        .begin(&path, saving, AudioRetention::OneDay, &Language::Automatic)
        .unwrap();
    let session_id = session.claim.session_id.clone();
    let half = SECOND as usize / 2;
    let microphone = |at: u64| {
        let (reader, mut writer) = Recording::open_at(at as usize);
        writer.push(&vec![0.5; half]);
        writer.finish();
        reader
    };
    let from = 2 * SECOND;
    let (capture, mut recording) = SystemAudioCapture::spawn_with(|mut writer, _| {
        writer.push(&vec![0.25; 3 * SECOND as usize]);
        writer.finish();
        Ok(())
    })
    .unwrap();
    capture.gaps().push(Gap {
        at: from,
        lasted: Duration::from_secs(60),
        kind: GapKind::Paused,
    });
    session.record(&capture, &mut recording).unwrap();
    let track = session.yours().unwrap();
    track.record(heard(microphone(SECOND)));
    track.record(heard(microphone(from)));
    let tenth = SECOND / 10;
    assert!(track.erase(from + 4 * tenth..from + 5 * tenth));
    drop(session);

    let audio = audio_of(&folder, &session_id);
    assert_eq!(
        played(&audio, Side::Theirs),
        vec![8_192; 3 * SECOND as usize]
    );
    let places: Vec<_> = played(&audio, Side::Yours)
        .chunks(tenth as usize)
        .map(|part| part.iter().all(|&sample| sample > 16_000))
        .collect();
    let mut expected = vec![false; 25];
    expected[10..15].fill(true);
    expected[20..24].fill(true);
    assert_eq!(places, expected);
    let unsaved = finish::unsaved_spans(&audio).unwrap();
    assert!(
        unsaved.is_empty(),
        "what was erased isn't lost: {unsaved:?}"
    );
}

fn is_anywhere(home: &Home, folder: &SessionsFolder, path: &Path, words: &str) -> bool {
    fs::read_to_string(path).unwrap().contains(words)
        || home.entries()[0].text.contains(words)
        || is_stored(folder, words)
}

#[test]
fn what_you_take_back_while_it_records_is_gone_however_the_session_ends() {
    for ends_whole in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let lines = vec![
            anonymous(1, line(0, "helo")),
            you(yours(0, SECRET)),
            yours(1, "quartz too"),
        ];
        let (kept, mut session, path) = recording(&home, &folder, &lines);
        let session_id = session.claim.session_id.clone();
        assert!(
            !folder
                .catalog
                .get(&session_id)
                .unwrap()
                .unwrap()
                .is_erasing_yours
        );

        // Its file still has the words, as when the end or a crash comes first.
        folder
            .erase_yours(&session_id.0, 0..2 * SECOND, &home.history, SaveHistory::On)
            .unwrap();
        let (home, folder) = if ends_whole {
            end_entry(&home, &kept, 2_000);
            session.set_history(Arc::clone(&home.history));
            session.end(SessionEnd::Whole(path.clone(), lines));
            (home, folder)
        } else {
            session.has_ended = true;
            drop((session, folder));
            let home = home.restarted();
            let folder = home.folder();
            sweep(&home, &folder);
            assert_eq!(row(&folder, &session_id).unwrap().state, State::Interrupted);
            assert!(!is_anywhere(&home, &folder, &path, "quartz"));
            let heard = both(side(&[(0, None, "Hello.")]), side(&[]));
            finish(&home, &folder, &session_id, &heard);
            (home, folder)
        };

        assert!(
            !is_anywhere(&home, &folder, &path, "quartz"),
            "{ends_whole}"
        );
        assert!(fs::read_to_string(&path).unwrap().contains("[00:00:00] "));
        let audio = audio_of(&folder, &session_id);
        assert!(
            played(&audio, Side::Yours)
                .iter()
                .all(|&sample| sample == 0)
        );
        assert_eq!(audio.saved_to(Side::Theirs).unwrap(), 2 * SECOND);
        assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
        assert!(!folder.transcript(&session_id.0).unwrap().is_changed_outside);
    }
}

#[test]
fn a_dictation_a_crash_follows_at_once_is_still_known() {
    let home = Home::new();
    let folder = home.folder();
    let (_, mut session, _) = recording(&home, &folder, &[line(0, "helo")]);
    let session_id = session.claim.session_id.clone();

    assert!(session.yours().unwrap().erase(SECOND..2 * SECOND));
    session.has_ended = true;
    drop(session);

    let erasing = folder.catalog.erasing_yours(&session_id).unwrap();
    assert_eq!(erasing, vec![SECOND..2 * SECOND]);
}

#[test]
fn a_session_with_nothing_left_after_what_you_took_back_is_gone() {
    let home = Home::new();
    let folder = home.folder();
    let lines = vec![you(yours(0, SECRET))];
    let (kept, mut session, path) = recording(&home, &folder, &lines);
    let session_id = session.claim.session_id.clone();
    folder
        .erase_yours(&session_id.0, 0..2 * SECOND, &home.history, SaveHistory::On)
        .unwrap();
    end_entry(&home, &kept, 2_000);
    session.set_history(Arc::clone(&home.history));

    session.end(SessionEnd::Whole(path.clone(), lines));

    assert_eq!(row(&folder, &session_id), None);
    assert!(!path.exists() && !folder.audio_path(&session_id).exists());
    assert!(home.entries().is_empty());
}

#[test]
fn a_dictation_heard_after_the_session_ended_takes_only_its_own_words() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = call(&home, &folder);
    let note = "\nmy own note\n";
    let text = fs::read_to_string(&path).unwrap() + note;
    fs::write(&path, &text).unwrap();
    let entry = home.entries()[0].id;
    home.history
        .save_result(
            home.history.mark(entry),
            "Summarize",
            "You said quartz too.",
            1,
        )
        .unwrap();
    let erase = |session_id: &str| {
        let span = SECOND..2 * SECOND;
        folder.erase_yours(session_id, span, &home.history, SaveHistory::On)
    };

    erase(&session_id.0).unwrap();

    let left = text.replace("[00:00:01] Your Microphone: quartz too\n\n", "");
    assert_ne!(left, text);
    assert_eq!(fs::read_to_string(&path).unwrap(), left);
    assert_eq!(home.entries()[0].text, left);
    assert!(home.history.results(entry).unwrap().is_empty());
    let yours = played(&audio_of(&folder, &session_id), Side::Yours);
    let (kept, erased) = yours.split_at(SECOND as usize);
    assert!(kept.iter().all(|&sample| sample != 0));
    assert!(erased.iter().all(|&sample| sample == 0));
    let gone = "2026-12-24T10-00-00Z-1a2b3c4d";
    assert!(matches!(erase(gone), Err(SessionError::Missing)));
}

#[test]
fn audio_that_cannot_be_erased_yet_is_never_used_and_goes_later() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = call(&home, &folder);
    let audio = folder.audio_path(&session_id);
    let aside = audio.with_extension("aside");
    fs::rename(&audio, &aside).unwrap();
    fs::write(&audio, "damaged").unwrap();
    fs::set_permissions(&audio, fs::Permissions::from_mode(0o600)).unwrap();

    folder
        .erase_yours(&session_id.0, 0..2 * SECOND, &home.history, SaveHistory::On)
        .unwrap();

    assert_eq!(fs::read_to_string(&path).unwrap(), THEIRS_LEFT);
    assert_eq!(folder.waiting().unwrap(), None);
    fs::rename(&aside, &audio).unwrap();
    sweep(&home, &folder);
    let yours = played(&audio_of(&folder, &session_id), Side::Yours);
    assert!(yours.iter().all(|&sample| sample == 0));
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
}

#[test]
fn a_dictation_inside_your_only_line_leaves_the_rest_to_the_final_pass() {
    let half = SECOND / 2;
    for (is_live, is_told, finds_words) in [
        (true, true, true),
        (true, false, true),
        (false, false, true),
        (false, false, false),
    ] {
        let home = Home::new();
        let folder = home.folder();
        let lines = vec![you(HeardLine {
            to: Duration::from_secs(2),
            ..yours(0, "a long line with a quartz")
        })];
        let erase = |session_id: &str| {
            folder
                .erase_yours(
                    session_id,
                    3 * half..2 * SECOND,
                    &home.history,
                    SaveHistory::On,
                )
                .unwrap();
        };
        let (session_id, path) = if is_live {
            let (kept, mut session, path) = recording(&home, &folder, &lines);
            let session_id = session.claim.session_id.clone();
            erase(&session_id.0);
            if is_told {
                fs::write(&path, "").unwrap();
            }
            end_entry(&home, &kept, 2_000);
            session.set_history(Arc::clone(&home.history));
            session.end(match is_told {
                true => SessionEnd::Wordless,
                false => SessionEnd::Whole(path.clone(), lines),
            });
            (session_id, path)
        } else {
            let (session_id, path) = ended(&home, &folder, lines);
            erase(&session_id.0);
            (session_id, path)
        };

        assert!(!path.exists() && home.entries().is_empty());
        assert!(!is_stored(&folder, "quartz"));
        assert!(states(&folder, &home.history).is_empty());
        sweep(&home, &folder);
        assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
        let words: &[_] = if finds_words {
            &[(0, None, "a long line")]
        } else {
            &[]
        };
        folder
            .improve_by(&session_id, &home.history, SaveHistory::On, |audio, _| {
                assert!(!audio.are_yours_silent().unwrap());
                Ok(both(side(&[]), side(words)))
            })
            .unwrap();

        if finds_words {
            let text = "[00:00:00] Your Microphone: a long line\n";
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            assert_eq!(home.entries()[0].text, text);
            assert_eq!(states(&folder, &home.history), []);
        } else {
            assert_eq!(row(&folder, &session_id), None);
            assert!(!folder.audio_path(&session_id).exists());
        }
    }
}

#[test]
fn clearing_history_takes_a_session_whose_words_wait_for_the_final_pass() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = ended(&home, &folder, vec![you(yours(0, SECRET))]);
    folder
        .erase_yours(&session_id.0, 0..SECOND, &home.history, SaveHistory::On)
        .unwrap();

    folder
        .clear(Some(HistorySection::Dictation), &home.history)
        .unwrap();
    assert!(row(&folder, &session_id).is_some());
    folder.clear(None, &home.history).unwrap();

    assert_eq!(row(&folder, &session_id), None);
    assert!(!folder.audio_path(&session_id).exists());
}

#[test]
fn a_failed_pass_of_a_session_without_words_can_run_again() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = ended(&home, &folder, vec![you(yours(0, SECRET))]);
    folder
        .erase_yours(&session_id.0, 0..SECOND, &home.history, SaveHistory::On)
        .unwrap();

    let failed = folder.improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
        Err(SessionError::SpeakerModel)
    });

    assert!(failed.is_err());
    assert_eq!(states(&folder, &home.history), [SavedState::PassFailed]);
    folder.retry_pass(&session_id.0).unwrap();
    assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
}

#[test]
fn a_dictation_that_takes_no_line_leaves_what_was_made_from_them() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = ended(&home, &folder, vec![line(0, "hi"), yours(1, "mine")]);
    let entry = home.entries()[0].id;
    home.history
        .save_result(home.history.mark(entry), "Summarize", "They said hi.", 1)
        .unwrap();

    folder
        .erase_yours(&session_id.0, 0..SECOND, &home.history, SaveHistory::On)
        .unwrap();

    assert_eq!(home.history.results(entry).unwrap().len(), 1);
    assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
}

/// Whether the live transcript has taken the words out before the session ends.
fn cut_live(path: &Path, lines: &[HeardLine]) -> Vec<HeardLine> {
    let left: Vec<_> = lines
        .iter()
        .filter(|line| line.side == Side::Theirs)
        .cloned()
        .collect();
    fs::write(path, Document::new(&left).text()).unwrap();
    left
}

#[test]
fn what_was_made_while_it_recorded_goes_with_the_words_you_took_back() {
    for (is_whole, is_dictation) in [(true, false), (false, false), (true, true), (false, true)] {
        let home = Home::new();
        let folder = home.folder();
        let lines = [line(0, "hello"), yours(1, SECRET)];
        let (kept, mut session, path) = recording(&home, &folder, &lines);
        let session_id = session.claim.session_id.0.clone();
        let entry = home.entries()[0].id;
        home.history
            .save_result(home.history.mark(entry), "Summarize", "You said quartz.", 1)
            .unwrap();

        let span = SECOND..2 * SECOND;
        if is_dictation {
            assert!(session.yours().unwrap().erase(span));
        } else {
            folder
                .erase_yours(&session_id, span, &home.history, SaveHistory::On)
                .unwrap();
        }
        let left = cut_live(&path, &lines);
        end_entry(&home, &kept, 2_000);
        session.set_history(Arc::clone(&home.history));
        session.end(match is_whole {
            true => SessionEnd::Whole(path.clone(), left),
            false => SessionEnd::CutShort,
        });

        assert!(home.history.results(entry).unwrap().is_empty());
        assert!(fs::read_to_string(&path).unwrap().contains("hello"));
    }
}

#[test]
fn a_dictation_long_after_your_last_words_leaves_what_was_made_from_them() {
    for is_whole in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let lines = vec![line(0, "hello"), yours(1, "hi")];
        let (kept, mut session, path) = recording(&home, &folder, &lines);
        let entry = home.entries()[0].id;
        home.history
            .save_result(home.history.mark(entry), "Summarize", "They said hello.", 1)
            .unwrap();

        assert!(session.yours().unwrap().erase(100 * SECOND..101 * SECOND));
        end_entry(&home, &kept, 2_000);
        session.set_history(Arc::clone(&home.history));
        session.end(match is_whole {
            true => SessionEnd::Whole(path.clone(), lines),
            false => SessionEnd::CutShort,
        });

        assert_eq!(home.history.results(entry).unwrap().len(), 1);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("Your Microphone: hi"), "{text}");
    }
}

#[test]
fn another_known_voice_at_your_microphone_goes_from_a_cut_short_session() {
    let home = Home::new();
    let folder = home.folder();
    let maya = SpeakerName::new("Maya").unwrap();
    let known = |name: &SpeakerName, line| HeardLine {
        label: Some(Label::Enrolled(name.clone())),
        ..line
    };
    let here = crate::speaker::at_microphone(&maya).unwrap();
    let lines = [
        known(&maya, line(0, "from afar")),
        known(&here, yours(1, SECRET)),
    ];
    let (_, mut session, path) = recording(&home, &folder, &lines);
    let session_id = session.claim.session_id.0.clone();
    folder
        .erase_yours(&session_id, 0..2 * SECOND, &home.history, SaveHistory::On)
        .unwrap();
    session.set_history(Arc::clone(&home.history));

    session.end(SessionEnd::CutShort);

    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text, "[00:00:00] Maya: from afar\n");
}

#[test]
fn a_note_written_before_a_failed_erasure_is_tried_again_stays_alone() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = call(&home, &folder);
    let transcripts = path.parent().unwrap();
    let mode = |mode| fs::set_permissions(transcripts, fs::Permissions::from_mode(mode)).unwrap();

    mode(0o500);
    folder
        .erase_yours(&session_id.0, 0..2 * SECOND, &home.history, SaveHistory::On)
        .unwrap();
    mode(0o700);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(SECRET), "the write failed");
    fs::write(&path, text + "\nmy own note\n").unwrap();
    sweep(&home, &folder);

    let left = format!("{THEIRS_LEFT}\nmy own note\n");
    assert_eq!(fs::read_to_string(&path).unwrap(), left);
    assert!(!is_anywhere(&home, &folder, &path, "quartz"));
    assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
}

#[test]
fn a_note_in_an_older_text_stays_without_the_words_you_took_back() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = call(&home, &folder);
    let live = fs::read_to_string(&path).unwrap();
    let transcripts = path.parent().unwrap();
    let mode = |mode| fs::set_permissions(transcripts, fs::Permissions::from_mode(mode)).unwrap();
    // The final pass hears other words, and its text can't go out.
    mode(0o500);
    folder
        .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
            Ok(both(
                side(&[(0, Some(Label::Anonymous(1)), "Hello.")]),
                side(&[(0, None, "silly phone hoarse")]),
            ))
        })
        .unwrap();
    mode(0o700);
    fs::write(&path, live + "\nmy own note\n").unwrap();

    erase_all(&home, &folder, &session_id);

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("Maya: hello") && text.contains("my own note"));
    assert!(!is_anywhere(&home, &folder, &path, "quartz"));
}

#[test]
fn a_note_in_a_session_where_only_you_spoke_stays() {
    for records in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let lines = vec![you(yours(0, SECRET))];
        let (kept, mut session, path) = recording(&home, &folder, &lines);
        let session_id = session.claim.session_id.clone();
        let text = Document::new(&lines).text() + "\nmy own note\n";
        if records {
            erase_all(&home, &folder, &session_id);
            fs::write(&path, &text).unwrap();
        }
        end_entry(&home, &kept, 2_000);
        session.set_history(Arc::clone(&home.history));
        session.end(SessionEnd::Whole(path.clone(), lines));
        if !records {
            fs::write(&path, &text).unwrap();
            erase_all(&home, &folder, &session_id);
        }

        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "my own note");
        assert_eq!(home.entries()[0].text.trim(), "my own note");
        assert!(!is_stored(&folder, "quartz"));
        assert!(!folder.audio_path(&session_id).exists());
    }
}

#[test]
fn words_of_theirs_nobody_judged_yet_outlive_your_side() {
    for records in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let (kept, mut session, path) = recording(&home, &folder, &[]);
        let session_id = session.claim.session_id.clone();
        if records {
            erase_all(&home, &folder, &session_id);
        }
        end_entry(&home, &kept, 2_000);
        session.set_history(Arc::clone(&home.history));
        session.end(SessionEnd::Undecided);
        if !records {
            erase_all(&home, &folder, &session_id);
        }

        assert_eq!(folder.waiting().unwrap().unwrap().session_id, session_id);
        folder
            .improve_by(&session_id, &home.history, SaveHistory::On, |audio, _| {
                assert_eq!(audio.saved_to(Side::Theirs).unwrap(), 2 * SECOND);
                assert!(audio.are_yours_silent().unwrap());
                Ok(both(side(&[(0, None, "Thank you.")]), side(&[])))
            })
            .unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "[00:00:00] Thank you.\n");
    }
}

#[test]
fn damaged_audio_that_owes_an_erasure_goes_at_its_deadline() {
    for is_whole in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let lines = vec![line(0, "hello"), yours(1, SECRET)];
        let (kept, mut session, path) = recording(&home, &folder, &lines);
        let session_id = session.claim.session_id.clone();
        end_entry(&home, &kept, 2_000);
        session.set_history(Arc::clone(&home.history));
        session.end(match is_whole {
            true => SessionEnd::Whole(path.clone(), lines),
            false => SessionEnd::CutShort,
        });
        let audio = folder.audio_path(&session_id);
        fs::write(
            &audio,
            vec![7; fs::metadata(&audio).unwrap().len() as usize],
        )
        .unwrap();
        erase_all(&home, &folder, &session_id);
        assert!(audio.exists());
        set(&folder, &session_id, "due=1");

        let shown = folder.saved(Some(&home.history)).unwrap();
        assert_eq!(shown.len(), 1, "the person hears of the deadline");
        folder
            .deadlines_seen(std::slice::from_ref(&session_id.0))
            .unwrap();
        set(&folder, &session_id, "warned=1");
        sweep(&home, &folder);

        assert!(!audio.exists());
        assert!(!row(&folder, &session_id).is_some_and(|session| session.is_erasing_yours));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("hello") && !text.contains("quartz"));
    }
}

#[test]
fn an_erasure_the_disk_refused_is_noted_before_the_session_can_be_used() {
    let home = Home::new();
    let folder = home.folder();
    let lines = vec![line(0, "hello")];
    let (_, session, path) = recording(&home, &folder, &lines);
    let session_id = session.claim.session_id.clone();
    let track = session.yours().unwrap();
    let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON your_erasures
         BEGIN SELECT RAISE(ABORT,'full'); END";
    folder.catalog.lock().execute_batch(refuse).unwrap();

    assert!(track.erase(SECOND..2 * SECOND));
    let ending = std::thread::spawn(move || session.end(SessionEnd::Whole(path, lines)));
    while track.erase(SECOND..2 * SECOND) {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(folder.waiting().unwrap(), None);
    let allow = "DROP TRIGGER refuse";
    folder.catalog.lock().execute_batch(allow).unwrap();
    ending.join().unwrap();

    let erasing = folder.catalog.erasing_yours(&session_id).unwrap();
    assert_eq!(erasing, vec![SECOND..2 * SECOND]);
    assert_eq!(folder.waiting().unwrap(), None);
}

#[test]
fn a_disk_that_stays_full_costs_the_audio_and_neither_the_text_nor_a_delete() {
    for end in ["whole", "undecided"] {
        let home = Home::new();
        let folder = home.folder();
        let lines = match end {
            "whole" => vec![line(0, "hello")],
            _ => Vec::new(),
        };
        let (kept, mut session, path) = recording(&home, &folder, &lines);
        let session_id = session.claim.session_id.clone();
        let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON your_erasures
             BEGIN SELECT RAISE(ABORT,'full'); END";
        folder.catalog.lock().execute_batch(refuse).unwrap();

        drop(session.keeper.take());
        session.note_erased(std::slice::from_ref(&(0..SECOND)), Duration::ZERO);
        end_entry(&home, &kept, 2_000);
        session.set_history(Arc::clone(&home.history));
        session.end(match end {
            "whole" => SessionEnd::Whole(path.clone(), lines),
            _ => SessionEnd::Undecided,
        });

        assert!(!folder.audio_path(&session_id).exists());
        assert_eq!(folder.waiting().unwrap(), None);
        assert!(states(&folder, &home.history).is_empty());
        if end == "whole" {
            assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:00] hello\n");
        } else {
            assert_eq!(row(&folder, &session_id), None);
        }
        folder.delete(&session_id.0, &home.history).unwrap();
        assert!(!path.exists());
    }
}

#[test]
fn a_note_is_owed_for_seven_days_after_the_call() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, path) = call(&home, &folder);
    folder.make_final_for_tests(&session_id.0).unwrap();
    let day = 24 * 60 * 60 * 1_000;
    for (days, is_owed) in [(6, true), (8, false)] {
        for reads_first in ["list", "entry"] {
            folder.owe_note(&session_id.0, 7, None).unwrap();
            let ended = crate::history::now_ms() - days * day;
            set(&folder, &session_id, &format!("ended={ended}"));
            if reads_first == "list" {
                assert_eq!(
                    folder.owed_notes(&home.history).unwrap().len(),
                    usize::from(is_owed)
                );
            }
            assert_eq!(
                folder.note_entry(&session_id.0, &home.history).is_ok(),
                is_owed
            );
        }
    }
    folder.owe_note(&session_id.0, 7, None).unwrap();
    fs::remove_file(path).unwrap();
    folder
        .restore(&session_id.0, &home.history, SaveHistory::On)
        .unwrap();
    assert!(
        folder.note_entry(&session_id.0, &home.history).is_err(),
        "a file that comes back brings no old note"
    );
}

#[test]
fn a_note_waits_until_the_words_you_took_back_are_gone() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = call(&home, &folder);
    let entry = home.entries()[0].id;
    folder.owe_note(&session_id.0, entry, None).unwrap();
    folder.make_final_for_tests(&session_id.0).unwrap();
    assert_eq!(
        folder.note_entry(&session_id.0, &home.history).unwrap(),
        entry
    );

    let all = std::slice::from_ref(&audio::ALL);
    folder
        .catalog
        .start_erasing_yours(&session_id, all, false)
        .unwrap();
    assert!(matches!(
        folder.note_entry(&session_id.0, &home.history),
        Err(SessionError::Busy)
    ));
    sweep(&home, &folder);
    assert_eq!(
        folder.note_entry(&session_id.0, &home.history).unwrap(),
        entry
    );

    rename_unwritten(&folder, &session_id, "Alex");
    assert!(matches!(
        folder.note_entry(&session_id.0, &home.history),
        Err(SessionError::Busy)
    ));
}

#[test]
fn an_erasure_that_waits_beside_other_work_gets_its_turn() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = call(&home, &folder);
    for _ in 0..50 {
        let claim = folder.claim(&session_id, Work::Changing).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| erase_all(&home, &folder, &session_id));
            for number in 0..4 {
                let (home, folder, session_id) = (&home, &folder, &session_id);
                scope.spawn(move || {
                    let _ = rename(home, folder, session_id, &format!("Maya {number}"));
                });
            }
            std::thread::sleep(Duration::from_millis(5));
            drop(claim);
        });
        assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
    }
}

#[test]
fn an_erasure_is_not_done_until_the_chats_are_forgotten() {
    for is_in_an_older_text in [false, true] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = call(&home, &folder);
        let span = SECOND..2 * SECOND;
        if is_in_an_older_text {
            // The final pass hears nothing of yours there, and its text can't
            // go out before someone writes into the file.
            let live = fs::read_to_string(&path).unwrap();
            let folder_of = path.parent().unwrap();
            let mode = |mode| fs::set_permissions(folder_of, fs::Permissions::from_mode(mode));
            mode(0o500).unwrap();
            folder
                .improve_by(&session_id, &home.history, SaveHistory::On, |_, _| {
                    Ok(both(
                        side(&[(0, Some(Label::Anonymous(1)), "Hello.")]),
                        side(&[(0, None, "Hm.")]),
                    ))
                })
                .unwrap();
            mode(0o700).unwrap();
            fs::write(&path, live + "\nmy own note\n").unwrap();
            let lines = folder.catalog.document(&session_id).unwrap().unwrap();
            let left = lines.without_yours_in(std::slice::from_ref(&span));
            assert_eq!(left, lines, "only the file has them");
        }
        let entry = home.entries()[0].id;
        let (asked, forgets) = mpsc::channel();
        let fails = std::sync::atomic::AtomicBool::new(true);
        home.history.forgets_chats(move |_, transcript| {
            let text = fs::read_to_string(transcript).unwrap();
            asked.send(text).unwrap();
            match fails.swap(false, std::sync::atomic::Ordering::SeqCst) {
                true => Err(HistoryError::Unavailable),
                false => Ok(()),
            }
        });

        folder
            .erase_yours(&session_id.0, span, &home.history, SaveHistory::On)
            .unwrap();
        let text = forgets.try_recv().unwrap();
        assert!(!text.contains("quartz too"), "{text}");
        assert!(row(&folder, &session_id).unwrap().is_erasing_yours);
        let made = home.history.mark(entry);
        home.history.save_result(made, "Polish", "x", 1).unwrap();
        sweep(&home, &folder);

        assert!(home.history.results(entry).unwrap().is_empty());
        assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
        assert!(!is_stored(&folder, "quartz too"));
        sweep(&home, &folder);
        assert_eq!(forgets.try_iter().count(), 1);
    }
}

#[test]
fn what_was_made_from_clean_text_outlives_the_call_unless_a_deletion_is_owed() {
    use crate::dictation::Utterance;
    use crate::system_transcription::live::{Live, Naming};

    for (is_whole, fails) in [(true, false), (false, false), (true, true), (false, true)] {
        let home = Home::new();
        let folder = home.folder();
        let is_failing = Arc::new(std::sync::atomic::AtomicBool::new(fails));
        home.history.forgets_chats({
            let is_failing = Arc::clone(&is_failing);
            move |_, _| match is_failing.load(std::sync::atomic::Ordering::SeqCst) {
                true => Err(HistoryError::Unavailable),
                false => Ok(()),
            }
        });
        let (mut sink, kept) = TranscriptFolders::at(home.directory.path())
            .start(None, Some(Arc::clone(&home.history)), SaveHistory::On)
            .unwrap();
        let path = kept.path().to_path_buf();
        let mut session = recorded(&folder, &path, kept.saving(), AudioRetention::OneDay);
        let session_id = session.claim.session_id.clone();
        let entry = home.entries()[0].id;
        let make = |text| {
            let mark = home.history.mark(entry);
            home.history.save_result(mark, "Polish", text, 1).unwrap();
        };
        let made = || -> Vec<String> {
            let results = home.history.results(entry).unwrap();
            results.into_iter().map(|result| result.text).collect()
        };
        let mut live = Live::new(&mut sink, Naming::AsHeard);
        let say = |live: &mut Live<'_>, side, at: u64, text: &str| {
            let span = at * SECOND..(at + 1) * SECOND;
            let said = Utterance::new(text, None, span.start, Some(span.clone()));
            let closing = aria_kit::transcription::SentenceBoundary::after(text);
            live.push(side, said, span.end, None, closing, None)
                .unwrap();
            live.file_waiting().unwrap();
        };
        say(&mut live, Side::Theirs, 0, "Hello.");

        // Your second deletion comes as a dictation does.
        for (at, is_dictation) in [(10, false), (20, true)] {
            say(&mut live, Side::Yours, at, SECRET);
            make("quoted");
            let span = at * SECOND..(at + 1) * SECOND;
            if !is_dictation {
                folder
                    .erase_yours(&session_id.0, span.clone(), &home.history, SaveHistory::On)
                    .unwrap();
            }
            assert!(session.yours().unwrap().erase(span.clone()));
            live.erase_yours(&span).unwrap();
            assert!(made().is_empty());
            make("clean");
        }
        is_failing.store(false, std::sync::atomic::Ordering::SeqCst);
        say(&mut live, Side::Theirs, 30, "Bye.");
        let lines = live.finish().unwrap().1;
        end_entry(&home, &kept, 31_000);
        session.set_history(Arc::clone(&home.history));
        session.end(match is_whole {
            true => SessionEnd::Whole(path, lines.iter().map(HeardLine::from).collect()),
            false => SessionEnd::CutShort,
        });

        let left: &[&str] = if fails { &[] } else { &["clean"] };
        assert_eq!(made(), left, "whole: {is_whole}");
        let session = row(&folder, &session_id).unwrap();
        assert!(!session.is_erasing_yours && !session.owes_quotes);
    }
}

#[test]
fn a_cut_short_session_is_finished_only_once_what_you_took_back_is_gone() {
    let home = Home::new();
    let live = format!("[00:00:00] helo\n\n[00:00:01] You: {SECRET}\n");
    let (session_id, path) = home.crashed(SaveHistory::On, &live);
    let home = home.restarted();
    let folder = home.folder();
    let all = std::slice::from_ref(&audio::ALL);
    folder
        .catalog
        .start_erasing_yours(&session_id, all, true)
        .unwrap();

    assert!(matches!(
        folder.start_finishing(&session_id.0),
        Err(SessionError::Busy)
    ));
    sweep(&home, &folder);

    assert!(folder.start_finishing(&session_id.0).is_ok());
    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:00:00] helo\n");
}

#[test]
fn words_taken_out_of_a_moved_transcript_leave_its_entry_too() {
    for is_whole in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let lines = vec![line(0, "hello"), yours(1, SECRET)];
        let (kept, session, path) = recording(&home, &folder, &lines);
        let session_id = session.claim.session_id.clone();
        end_entry(&home, &kept, 2_000);
        session.end(match is_whole {
            true => SessionEnd::Whole(path.clone(), lines),
            false => SessionEnd::CutShort,
        });
        let entry = home.entries()[0].id;
        fs::remove_file(&path).unwrap();
        sweep_all(&home, &folder);
        assert!(home.entries()[0].text.contains("quartz"));

        erase_all(&home, &folder, &session_id);

        let left = if is_whole { "[00:00:00] hello\n" } else { "" };
        assert_eq!(home.entries()[0].text, left);
        assert_eq!(home.entries()[0].id, entry);
        assert!(!path.exists() && !is_stored(&folder, "quartz"));
    }
}

#[test]
fn a_finish_says_why_an_erasure_it_waits_for_cannot_be_done() {
    for is_audio_damaged in [true, false] {
        let home = Home::new();
        let live = format!("[00:00:01] You: {SECRET}\n");
        let (session_id, path) = home.crashed(SaveHistory::On, &live);
        let home = home.restarted();
        let folder = home.folder();
        let all = std::slice::from_ref(&audio::ALL);
        let noted = folder.catalog.start_erasing_yours(&session_id, all, true);
        assert!(noted.unwrap());
        if is_audio_damaged {
            fs::write(folder.audio_path(&session_id), vec![7; 8_192]).unwrap();
        } else {
            // No longer text.
            fs::write(&path, [0xff, 0xfe]).unwrap();
        }
        sweep(&home, &folder);
        assert!(row(&folder, &session_id).unwrap().is_erasing_yours);

        let refused = folder.start_finishing(&session_id.0).err().unwrap();
        assert!(!matches!(refused, SessionError::Busy), "{refused:?}");
    }
}

/// Saves a note that quotes [`SECRET`], and titles its entry.
fn noted(home: &Home) -> u64 {
    let entry = home.entries()[0].id;
    let title = crate::history::Title::new("Quartz").unwrap();
    let mark = home.history.mark(entry);
    home.history
        .save_titled_result(mark, "Note", "You said quartz.", &title, 1)
        .unwrap();
    entry
}

/// Swaps the transcripts folder for a link to a drive that isn't connected.
/// Returns what connects it again.
fn disconnect(home: &Home) -> impl FnOnce() {
    let folder = home
        .directory
        .path()
        .join(aria_settings::TRANSCRIPTS_DIRECTORY);
    let drive = home.directory.path().join("drive");
    fs::rename(&folder, &drive).unwrap();
    std::os::unix::fs::symlink("/no/such/drive", &folder).unwrap();
    move || {
        fs::remove_file(&folder).unwrap();
        fs::rename(&drive, &folder).unwrap();
    }
}

/// A cut-short call whose file and entry have [`SECRET`].
fn cut_short(home: &Home, folder: &Arc<SessionsFolder>) -> (SessionId, PathBuf) {
    let lines = [line(0, "hello"), yours(1, SECRET)];
    let (kept, mut session, path) = recording(home, folder, &lines);
    let session_id = session.claim.session_id.clone();
    end_entry(home, &kept, 2_000);
    session.set_history(Arc::clone(&home.history));
    session.end(SessionEnd::CutShort);
    (session_id, path)
}

#[test]
fn what_you_took_back_while_the_drive_was_away_goes_once_it_is_there() {
    for has_ended in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = match has_ended {
            true => call(&home, &folder),
            false => cut_short(&home, &folder),
        };
        let entry = noted(&home);
        let connect = disconnect(&home);

        erase_all(&home, &folder, &session_id);
        assert!(home.history.results(entry).unwrap().is_empty());
        let shown = home.entries().remove(0);
        assert_eq!(shown.title, None);
        assert!(shown.text.contains("hello"), "{}", shown.text);
        assert!(!shown.text.contains("quartz"), "{}", shown.text);
        let opened = home.history.get(entry).unwrap().text;
        assert!(!opened.contains("quartz"), "{opened}");
        let query = HistoryQuery {
            section: None,
            query: "quartz".into(),
            before_id: None,
            limit: 10,
            collapse_chats: false,
        };
        assert!(home.history.list(&query).unwrap().entries.is_empty());
        sweep(&home, &folder);
        assert!(row(&folder, &session_id).unwrap().is_erasing_yours);
        connect();
        assert!(fs::read_to_string(&path).unwrap().contains(SECRET));
        sweep(&home, &folder);

        assert!(!is_anywhere(&home, &folder, &path, "quartz"));
        assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
        assert_eq!(home.entries()[0].text, fs::read_to_string(&path).unwrap());
    }
}

#[test]
fn an_excerpt_that_lost_too_much_is_whole_again_once_the_drive_is_back() {
    let home = Home::new();
    let folder = home.folder();
    // The excerpt ends in your line, so only the file says that another
    // follows soon.
    let long = "word ".repeat(300);
    let lines = [yours(0, &long), yours(2, "and more")];
    let (kept, mut session, path) = recording(&home, &folder, &lines);
    let session_id = session.claim.session_id.clone();
    end_entry(&home, &kept, 2_000);
    session.set_history(Arc::clone(&home.history));
    session.end(SessionEnd::CutShort);
    let before = home.entries()[0].text.clone();
    let connect = disconnect(&home);
    folder
        .erase_yours(
            &session_id.0,
            60 * SECOND..61 * SECOND,
            &home.history,
            SaveHistory::On,
        )
        .unwrap();
    assert_ne!(home.entries()[0].text, before);

    connect();
    sweep(&home, &folder);

    assert!(fs::read_to_string(&path).unwrap().contains("word word"));
    assert_eq!(home.entries()[0].text, before);
}

#[test]
fn a_dictation_that_takes_no_line_keeps_the_note_while_the_drive_is_away() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = ended(&home, &folder, vec![line(0, "hi"), yours(1, "mine")]);
    let entry = noted(&home);
    let excerpt = home.entries()[0].text.clone();
    let _connect = disconnect(&home);

    folder
        .erase_yours(&session_id.0, 0..SECOND, &home.history, SaveHistory::On)
        .unwrap();

    assert_eq!(home.history.results(entry).unwrap().len(), 1);
    assert_eq!(home.entries()[0].text, excerpt);
}

#[test]
fn a_finish_says_that_the_drive_is_away() {
    let home = Home::new();
    let folder = home.folder();
    let (session_id, _) = cut_short(&home, &folder);
    let _connect = disconnect(&home);
    erase_all(&home, &folder, &session_id);
    assert!(row(&folder, &session_id).unwrap().is_erasing_yours);

    let refused = folder.start_finishing(&session_id.0).err().unwrap();
    assert!(!matches!(refused, SessionError::Busy), "{refused:?}");
}

#[test]
fn a_full_disk_costs_no_words_that_you_kept() {
    let home = Home::new();
    let folder = home.folder();
    let lines = [line(0, "hello"), yours(1, "I said this and kept it")];
    let (_, mut session, path) = recording(&home, &folder, &lines);
    let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON your_erasures
         BEGIN SELECT RAISE(ABORT,'full'); END";
    folder.catalog.lock().execute_batch(refuse).unwrap();
    // The live transcript took out exactly the dictation.
    let dictation = 5 * SECOND..6 * SECOND;
    home.history
        .erased_live(&path, dictation.clone(), true)
        .unwrap();
    session.set_history(Arc::clone(&home.history));

    session.note_erased(std::slice::from_ref(&dictation), Duration::ZERO);

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("I said this and kept it"), "{text}");
}

#[test]
fn due_audio_goes_although_the_drive_is_away() {
    for has_ended in [true, false] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, _) = match has_ended {
            true => call(&home, &folder),
            false => cut_short(&home, &folder),
        };
        let _connect = disconnect(&home);
        set(&folder, &session_id, "due=1,warned=1");

        erase_all(&home, &folder, &session_id);

        assert!(!folder.audio_path(&session_id).exists());
    }
}

#[test]
fn a_disk_that_stays_full_keeps_no_words_you_took_back() {
    for delays in ["nothing", "history", "file"] {
        let home = Home::new();
        let folder = home.folder();
        let lines = [line(0, "hello"), yours(1, SECRET)];
        let (kept, mut session, path) = recording(&home, &folder, &lines);
        let session_id = session.claim.session_id.clone();
        let entry = home.entries()[0].id;
        home.history
            .save_result(home.history.mark(entry), "Note", "You said quartz.", 1)
            .unwrap();
        let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON your_erasures
             BEGIN SELECT RAISE(ABORT,'full'); END";
        folder.catalog.lock().execute_batch(refuse).unwrap();
        let transcripts = path.parent().unwrap();
        let mode = |mode| fs::set_permissions(transcripts, fs::Permissions::from_mode(mode));
        let is_full = Arc::new(std::sync::atomic::AtomicBool::new(delays == "history"));
        home.history.forgets_chats({
            let is_full = Arc::clone(&is_full);
            move |_, _| match is_full.load(std::sync::atomic::Ordering::SeqCst) {
                true => Err(HistoryError::Unavailable),
                false => Ok(()),
            }
        });
        if delays == "file" {
            mode(0o500).unwrap();
        }

        assert!(session.yours().unwrap().erase(SECOND..2 * SECOND));
        drop(session.keeper.take());
        end_entry(&home, &kept, 2_000);
        session.set_history(Arc::clone(&home.history));
        session.note_erased(std::slice::from_ref(&(SECOND..2 * SECOND)), Duration::ZERO);
        session.end(SessionEnd::Whole(path.clone(), lines[..1].to_vec()));
        if delays != "nothing" {
            sweep(&home, &folder);
            assert!(!folder.has_settled_text(&session_id.0).unwrap(), "{delays}");
            mode(0o700).unwrap();
            is_full.store(false, std::sync::atomic::Ordering::SeqCst);
            let allow = "DROP TRIGGER refuse";
            folder.catalog.lock().execute_batch(allow).unwrap();
            sweep(&home, &folder);
        }

        assert!(!folder.audio_path(&session_id).exists());
        assert!(!is_anywhere(&home, &folder, &path, "quartz"), "{delays}");
        assert!(home.history.results(entry).unwrap().is_empty(), "{delays}");
        assert!(fs::read_to_string(&path).unwrap().contains("hello"));
        folder.delete(&session_id.0, &home.history).unwrap();
        assert!(!path.exists());
    }
}

#[test]
fn a_restored_transcript_never_has_words_that_still_wait_to_be_erased() {
    for is_audio_damaged in [false, true] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = call(&home, &folder);
        let all = std::slice::from_ref(&audio::ALL);
        folder
            .catalog
            .start_erasing_yours(&session_id, all, false)
            .unwrap();
        fs::remove_file(&path).unwrap();
        if is_audio_damaged {
            fs::write(folder.audio_path(&session_id), vec![7; 8_192]).unwrap();
        }

        folder
            .restore(&session_id.0, &home.history, SaveHistory::On)
            .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), THEIRS_LEFT);
        assert_eq!(home.entries()[0].text, THEIRS_LEFT);
    }
}

#[test]
fn a_name_given_while_an_erasure_waits_brings_no_word_back() {
    for is_file_clean in [false, true] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = call(&home, &folder);
        let all = std::slice::from_ref(&audio::ALL);
        folder
            .catalog
            .start_erasing_yours(&session_id, all, false)
            .unwrap();
        if is_file_clean {
            fs::write(&path, THEIRS_LEFT).unwrap();
        }

        rename(&home, &folder, &session_id, "Alex").unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, THEIRS_LEFT.replace("Maya", "Alex"));
    }
}

#[test]
fn an_erasure_waits_until_its_file_is_sure_to_stay() {
    for (has_ended, is_clean) in [(true, false), (false, false), (true, true), (false, true)] {
        let home = Home::new();
        let folder = home.folder();
        let (session_id, path) = match (has_ended, is_clean) {
            (true, false) => call(&home, &folder),
            (true, true) => ended(&home, &folder, vec![line(0, "hello")]),
            (false, _) => cut_short(&home, &folder),
        };
        if is_clean {
            fs::write(&path, "[00:00:00] hello\n").unwrap();
        }
        let entry = noted(&home);
        let transcripts = path.parent().unwrap();
        let mode = |mode| fs::set_permissions(transcripts, fs::Permissions::from_mode(mode));

        // Files can be replaced there, and the folder can't be synced.
        mode(0o300).unwrap();
        erase_all(&home, &folder, &session_id);
        assert!(!fs::read_to_string(&path).unwrap().contains(SECRET));
        assert!(row(&folder, &session_id).unwrap().is_erasing_yours);
        if !is_clean {
            assert!(home.history.results(entry).unwrap().is_empty());
        }
        mode(0o700).unwrap();
        sweep(&home, &folder);

        assert!(!row(&folder, &session_id).unwrap().is_erasing_yours);
        if !is_clean {
            assert!(!is_anywhere(&home, &folder, &path, "quartz"));
        }
    }
}
