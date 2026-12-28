use std::io::{BufRead as _, IsTerminal as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;

use anyhow::Context as _;
use aria_daemon::{Answer, DaemonSession, FlowSnapshot, MicrophoneState, Question, QuestionKind};
use aria_platform::runtime::PreparedRuntimePaths;

use super::{output, print_transcript, running_state, start};

type Name = Arc<str>;

#[derive(Default)]
struct Asked {
    open: Option<(Name, Question)>,
    microphone: Option<(Name, MicrophoneState)>,
    /// Whether the next line can confirm deleting what the microphone recorded.
    confirms_delete: bool,
    replacing: Option<Answered>,
}

type Answered = (Name, u32);

/// Goes on with the next session when an answer starts one.
pub(super) fn follow_calls(
    paths: &PreparedRuntimePaths,
    session: &DaemonSession,
    output: Option<PathBuf>,
) -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!("--interactive needs a terminal to ask in");
    }
    start(session, output, true)?;
    let asked = Arc::default();
    let started = answer_from_stdin(DaemonSession::connect_at(paths)?, Arc::clone(&asked))?;
    loop {
        let follow = session.follow_system_transcription()?;
        let Some(mut last) = session.system_transcription_status()?.flow else {
            return Ok(());
        };
        show(&last, None, &asked)?;
        print_transcript(follow, |flow| {
            show(&flow, Some(&last), &asked)?;
            last = flow;
            Ok(())
        })?;
        let replacing = {
            let mut asked = lock(&asked);
            asked.open = None;
            asked
                .replacing
                .take()
                .filter(|(session_id, _)| *session_id == last.session_id)
        };
        // The session ends before the answer that ends it returns.
        let next = replacing.and_then(|answer| started.iter().find(|(other, _)| *other == answer));
        if !matches!(next, Some((_, true))) {
            return Ok(());
        }
    }
}

/// Returns, for each answer that was to start a session, whether one started.
fn answer_from_stdin(
    session: DaemonSession,
    asked: Arc<Mutex<Asked>>,
) -> anyhow::Result<mpsc::Receiver<(Answered, bool)>> {
    let (send, started) = mpsc::channel();
    thread::Builder::new()
        .name("aria-answers".into())
        .spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                let mut now = lock(&asked);
                let microphone = now.microphone.clone();
                let confirms_delete = std::mem::take(&mut now.confirms_delete);
                if let Some((session_id, state)) = microphone
                    && let Some(change) = microphone_change(state, confirms_delete, &line)
                {
                    let (is_wanted, deletes) = match change {
                        Change::Add => (Some(true), false),
                        Change::Remove => (Some(false), false),
                        Change::AskToDelete => {
                            now.confirms_delete = true;
                            eprintln!(
                                "-- remove the microphone, and delete all it recorded and your \
                                 lines? A file from --output keeps the lines it has. (y: delete)"
                            );
                            continue;
                        }
                        Change::Delete => (Some(false), true),
                    };
                    drop(now);
                    if let Err(error) =
                        session.set_session_microphone(&session_id, is_wanted, deletes)
                    {
                        eprintln!("Aria couldn't do that: {error}");
                    } else if deletes {
                        eprintln!("-- deleted what the microphone recorded");
                    }
                    continue;
                }
                let Some((session_id, question)) = now.open.clone() else {
                    continue;
                };
                let Some(answer) = answer_to(&question, &line) else {
                    eprintln!("{}", choices(&question));
                    continue;
                };
                now.open = None;
                if answer == Answer::StartNew {
                    now.replacing = Some((Arc::clone(&session_id), question.id));
                }
                drop(now);
                let answered = session.answer_session(&session_id, question.id, answer);
                if let Err(error) = &answered {
                    eprintln!("Aria couldn't do that: {error}");
                }
                if answer == Answer::StartNew {
                    let _ = send.send(((session_id, question.id), answered.is_ok()));
                }
            }
        })
        .context("couldn't start to read answers")?;
    Ok(started)
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    Add,
    Remove,
    AskToDelete,
    Delete,
}

fn microphone_change(state: MicrophoneState, confirms_delete: bool, line: &str) -> Option<Change> {
    let switched = match state {
        MicrophoneState::Unavailable => return None,
        MicrophoneState::Off | MicrophoneState::Waiting => Change::Add,
        MicrophoneState::On | MicrophoneState::Failing => Change::Remove,
    };
    match line.trim().to_ascii_lowercase().as_str() {
        "m" => Some(switched),
        "d" => Some(Change::AskToDelete),
        "y" if confirms_delete => Some(Change::Delete),
        _ => None,
    }
}

fn answer_to(question: &Question, line: &str) -> Option<Answer> {
    match line.trim().to_ascii_lowercase().as_str() {
        "c" if question.can_continue => Some(Answer::Continue),
        "n" if question.kind != QuestionKind::CallOver => Some(Answer::StartNew),
        "e" => Some(Answer::End),
        _ => None,
    }
}

fn show(
    flow: &FlowSnapshot,
    last: Option<&FlowSnapshot>,
    asked: &Mutex<Asked>,
) -> anyhow::Result<()> {
    {
        let mut asked = lock(asked);
        let session = || Arc::clone(&flow.session_id);
        asked.open = flow.question.clone().map(|question| (session(), question));
        asked.microphone = Some((session(), flow.microphone));
    }
    if flow.has_ended {
        return Ok(());
    }
    if last.is_none_or(|last| last.app != flow.app) {
        match &flow.app {
            Some(app) => outln!(
                "-- hearing only {app}; Aria can't tell when your next call there starts, \
                 so stop between calls"
            )?,
            None => outln!("-- hearing everything this Mac plays")?,
        }
    }
    if last.map_or(MicrophoneState::Unavailable, |last| last.microphone) != flow.microphone {
        match flow.microphone {
            MicrophoneState::Unavailable => {}
            MicrophoneState::Off => {
                outln!("-- microphone off (m: add it, d: delete what it recorded)")?;
            }
            MicrophoneState::Waiting => {
                outln!(
                    "-- the microphone waits for the call, and nothing from it is saved yet \
                     (m: record it now, d: remove it)"
                )?;
            }
            MicrophoneState::On => {
                outln!(
                    "-- microphone on (m: remove it, d: remove it and delete what it recorded)"
                )?;
            }
            MicrophoneState::Failing => {
                outln!("-- the microphone can't be opened; the other side is still transcribed")?;
            }
        }
    }
    let was = |is: fn(&FlowSnapshot) -> bool| last.is_some_and(is);
    if flow.is_blind && !was(|last| last.is_blind) {
        outln!("-- Aria can't see which apps use audio, so it can't tell a call")?;
    }
    if flow.is_mac_audio_failing != was(|last| last.is_mac_audio_failing) {
        outln!(
            "-- {}",
            match flow.is_mac_audio_failing {
                true => "what this Mac plays can't be heard now; Aria keeps trying",
                false => "what this Mac plays is heard again",
            }
        )?;
    }
    let state = running_state(Some(flow));
    if state != running_state(last) {
        outln!("-- {state}")?;
    }
    if let Some(question) = &flow.question
        && last.and_then(|last| last.question.as_ref()) != Some(question)
    {
        outln!("-- {}", wording(question))?;
        outln!("   {}", choices(question))?;
    }
    output::flush()?;
    Ok(())
}

fn wording(question: &Question) -> String {
    let call = question.call.as_deref().unwrap_or("another app");
    match question.kind {
        QuestionKind::CallOver => format!("is your {call} call over? Aria is still recording"),
        QuestionKind::AnotherCall => format!("a call started in {call}"),
        QuestionKind::Slept => "this Mac was asleep".to_owned(),
    }
}

fn choices(question: &Question) -> String {
    let mut choices = Vec::new();
    if question.can_continue {
        choices.push(match question.kind {
            QuestionKind::CallOver => "c: not over",
            QuestionKind::AnotherCall => "c: keep transcribing the first",
            QuestionKind::Slept => "c: continue",
        });
    }
    if question.kind != QuestionKind::CallOver {
        choices.push("n: end and start new");
    }
    choices.push("e: end");
    choices.join(", ")
}

fn lock(asked: &Mutex<Asked>) -> MutexGuard<'_, Asked> {
    asked.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m_and_d_change_the_microphone_only_where_there_is_one() {
        use Change::{Add, AskToDelete, Delete, Remove};
        use MicrophoneState::{Failing, Off, On, Unavailable, Waiting};
        for (state, confirms_delete, line, change) in [
            (On, false, " M ", Some(Remove)),
            (Failing, false, "m", Some(Remove)),
            (Off, false, "m", Some(Add)),
            (Waiting, false, "m", Some(Add)),
            (Off, false, "d", Some(AskToDelete)),
            (On, true, "y", Some(Delete)),
            (On, false, "y", None),
            (On, true, "e", None),
            (Unavailable, false, "m", None),
        ] {
            assert_eq!(microphone_change(state, confirms_delete, line), change);
        }
    }

    #[test]
    fn only_an_offered_answer_is_taken() {
        let ask = |kind, can_continue| Question {
            id: 1,
            kind,
            call: None,
            can_continue,
        };
        for (question, line, answer) in [
            (
                ask(QuestionKind::CallOver, true),
                " C ",
                Some(Answer::Continue),
            ),
            (ask(QuestionKind::CallOver, true), "n", None),
            (ask(QuestionKind::AnotherCall, false), "c", None),
            (
                ask(QuestionKind::AnotherCall, false),
                "n",
                Some(Answer::StartNew),
            ),
            (ask(QuestionKind::Slept, true), "e", Some(Answer::End)),
            (ask(QuestionKind::Slept, true), "", None),
        ] {
            assert_eq!(answer_to(&question, line), answer, "{question:?} {line:?}");
        }
    }
}
