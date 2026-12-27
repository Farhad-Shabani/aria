use std::io::IsTerminal;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_daemon::{
    AUTO_STOP, AudioSaving, DaemonSession, Ended, FlowSnapshot, ParagraphJoin, SpeakerModel,
    StopReason, SystemTranscriptionFollow, SystemTranscriptionSnapshot, SystemTranscriptionStage,
    SystemTranscriptionStarted, TextOnly, TranscriptSaving,
};
use aria_settings::AudioRetention;
use clap::Subcommand;

use super::{output, runtime_paths};

mod interactive;

#[derive(Subcommand)]
pub(super) enum TranscribeCommand {
    /// Start transcribing what this machine plays into a transcript file
    Start {
        /// Append the transcript to this exact file instead of a timestamped
        /// one in ~/.aria/transcripts or ~/.aria/unsaved
        #[arg(long, short)]
        output: Option<std::path::PathBuf>,
        /// Print the transcript here as it grows, until Ctrl-C or stop
        #[arg(long, short)]
        follow: bool,
        /// Follow the call: end with it, and ask here when it isn't clear
        /// whether it goes on. During a call, records your microphone too.
        /// Prints the transcript as --follow does
        #[arg(long, short)]
        interactive: bool,
    },
    /// Print the running transcript as it grows
    Follow,
    /// Stop transcribing
    Stop,
    /// Report whether Transcription is running and where it writes, or which
    /// app is in a call
    Status,
    /// Start when idle, stop when transcribing
    Toggle {
        /// Transcript file to use when this toggle starts Transcription
        #[arg(long, short)]
        output: Option<std::path::PathBuf>,
    },
}

pub(super) fn run(command: TranscribeCommand) -> anyhow::Result<()> {
    let paths = runtime_paths()?;
    let session = DaemonSession::connect_at(&paths)?;
    match command {
        TranscribeCommand::Start {
            output,
            follow,
            interactive,
        } => {
            if interactive {
                return interactive::follow_calls(&paths, &session, output);
            }
            start(&session, output, false)?;
            if follow {
                print_transcript(session.follow_system_transcription()?, show_pauses())?;
            }
            Ok(())
        }
        TranscribeCommand::Follow => {
            let follow = session.follow_system_transcription()?;
            warn_unlabeled(follow.speaker_model);
            print_transcript(follow, show_pauses())
        }
        TranscribeCommand::Stop => stop(&session),
        TranscribeCommand::Status => {
            let status = session.system_transcription_status()?;
            let has_failed = !status.running && matches!(status.ended, Some(Ended::Failed(_)));
            match status.ended {
                _ if status.running => {
                    let state = running_state(status.flow.as_ref());
                    outln!("{state} -> {}", status.transcript.display())?;
                    warn_compromises(&status);
                }
                Some(Ended::Stopped(StopReason::AutoStop)) => {
                    outln!(
                        "not transcribing; the last transcription {}",
                        auto_stopped()
                    )?;
                }
                Some(Ended::Stopped(StopReason::CallEnded)) => {
                    outln!("not transcribing; the last transcription stopped when its call ended")?;
                }
                Some(Ended::Stopped(StopReason::Unanswered)) => {
                    outln!("not transcribing; the last transcription {UNANSWERED}")?;
                }
                Some(Ended::Stopped(StopReason::Asked)) | None => outln!("not transcribing")?,
                Some(Ended::Failed(failure)) => {
                    outln!("not transcribing; the last transcription failed: {failure}")?;
                }
            }
            if let Some(alert) = status.call_alert {
                outln!(
                    "a {} call seems to be on; `aria transcribe start --interactive` transcribes it",
                    alert.call_name()
                )?;
            }
            if has_failed {
                std::process::exit(1);
            }
            Ok(())
        }
        TranscribeCommand::Toggle { output } => {
            if session.system_transcription_status()?.running {
                stop(&session)
            } else {
                start(&session, output, false)
            }
        }
    }
}

fn start(
    session: &DaemonSession,
    output: Option<std::path::PathBuf>,
    follows_calls: bool,
) -> anyhow::Result<()> {
    // A script prints to no terminal, so nobody would learn that audio is kept.
    let person_started = std::io::stdout().is_terminal();
    let explained = if person_started {
        explain(session)?
    } else {
        None
    };
    let started =
        session.system_transcription_start(output, explained, person_started, follows_calls)?;
    report(&started, session.system_transcription_status())
}

/// A `status` that can't be read must not hide that Aria records now.
fn report(
    started: &SystemTranscriptionStarted,
    status: Result<SystemTranscriptionSnapshot, impl std::fmt::Display>,
) -> anyhow::Result<()> {
    let flow = status.as_ref().ok().and_then(|status| status.flow.as_ref());
    let state = running_state(flow);
    let already = if started.already_running {
        "already "
    } else {
        ""
    };
    outln!("{already}{state} -> {}", started.transcript.display())?;
    let unsaved = match started.saving {
        TranscriptSaving::HistoryOff => Some("history is off"),
        TranscriptSaving::HistoryFull => Some("transcription history is full"),
        TranscriptSaving::History | TranscriptSaving::Output => None,
    };
    if let Some(reason) = unsaved {
        outln!("unsaved because {reason}; open Aria to save or discard it when it ends")?;
    }
    match started.text_only {
        Some(TextOnly::StorageUnavailable) => eprintln!(
            "only the text is kept this time, because Aria can't open its storage; \
             is your Keychain locked?"
        ),
        Some(TextOnly::NotExplained) => eprintln!(
            "only the text is kept; run `aria transcribe start` in a terminal to keep audio too"
        ),
        None => {}
    }
    warn_unlabeled(started.speaker_model);
    match status {
        Ok(status) => warn_compromises(&status),
        Err(error) => eprintln!("Aria couldn't check how it goes: {error}"),
    }
    Ok(())
}

fn running_state(flow: Option<&FlowSnapshot>) -> &'static str {
    match flow {
        Some(flow) if flow.is_paused => "paused",
        Some(flow) if flow.question.as_ref().is_some_and(|open| open.kind.holds()) => {
            "paused until its question is answered"
        }
        Some(_) | None => "transcribing",
    }
}

fn show_pauses() -> impl FnMut(FlowSnapshot) -> anyhow::Result<()> {
    let mut last = running_state(None);
    move |flow| {
        let now = running_state(Some(&flow));
        if now != last && !flow.has_ended {
            outln!("-- {now}")?;
            last = now;
        }
        Ok(())
    }
}

fn warn_compromises(status: &SystemTranscriptionSnapshot) {
    if status.is_low_on_space {
        eprintln!("less than 1 GB is free on this disk; free some space to keep transcribing");
    }
    if let Some(language) = &status.unsupported_language {
        eprintln!("the speech model doesn't support `{language}`, so Aria detects the language");
    }
    match status.audio_saving {
        Some(AudioSaving::Late) => {
            eprintln!("the disk is slow, so the audio waits in memory; the transcript goes on");
        }
        Some(AudioSaving::Incomplete) => {
            eprintln!("some of the audio could not be saved; the transcript goes on");
        }
        Some(AudioSaving::OnTime) | None => {}
    }
}

/// Explains recording before the first session that keeps audio, and returns
/// the version shown.
fn explain(session: &DaemonSession) -> anyhow::Result<Option<u32>> {
    let needed = session.system_transcription_status()?.explanation_needed;
    if needed != Some(EXPLANATION_VERSION) {
        return Ok(None);
    }
    let retention = session
        .get_settings()?
        .settings
        .transcription_audio_retention;
    let deleted = match retention {
        AudioRetention::UntilFinal => "as soon as the transcript is done",
        AudioRetention::OneDay => "24 hours after the transcript is done",
        AudioRetention::WithTranscript => "when you delete the transcript",
    };
    outln!(
        "Aria records both sides of a call: what your Mac plays, and your microphone.\n\
         It turns the microphone on when one app plays sound and uses it, which can be wrong.\n\
         Here it does so only with `--interactive`. Muting yourself in the call's app doesn't mute Aria.\n\
         Tell everyone on a call before you record it. In many places, they have to agree.\n\
         The audio stays on this Mac, encrypted. It is deleted {deleted}.\n\
         Change that with `aria settings set transcription.audio_retention`.\n"
    )?;
    Ok(needed)
}

/// The version of the explanation [`explain`] words.
const EXPLANATION_VERSION: u32 = 2;

fn warn_unlabeled(speaker_model: SpeakerModel) {
    if speaker_model == SpeakerModel::Missing {
        eprintln!(
            "speakers stay unlabeled: no speaker model at `speaker.model`; \
             run `aria models download speaker`, or fix the path"
        );
    }
}

const UNANSWERED: &str = "stopped itself, because nobody answered its question";

fn auto_stopped() -> String {
    format!(
        "stopped itself after {} minutes without speech",
        AUTO_STOP.as_secs() / 60
    )
}

/// From a daemon that marks no paragraphs, a wait this long between
/// segments opens a new line.
const UNMARKED_PARAGRAPH_GAP: Duration = Duration::from_secs(3);

/// Streams the running session's segments here as they finalize, until Ctrl-C
/// or stop. Labels are the speaker tracker's as each segment arrives. The
/// transcript file may settle on others.
fn print_transcript(
    follow: SystemTranscriptionFollow,
    mut show_flow: impl FnMut(FlowSnapshot) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let writing = follow.transcript.clone();

    // The open paragraph's label; `None` while none is open.
    let mut open_label: Option<Option<Arc<str>>> = None;
    let mut last_segment = Instant::now();
    let mut ending = None;
    for stage in follow {
        match stage? {
            // The terminal only appends, so lines that set later stay as
            // first printed.
            SystemTranscriptionStage::Started { .. }
            | SystemTranscriptionStage::LinesRevised { .. } => {}
            SystemTranscriptionStage::SegmentTranscribed {
                text,
                speaker,
                at_seconds,
                paragraph_join,
                ..
            } => {
                let label = speaker.label().cloned();
                let opens = match paragraph_join {
                    Some(ParagraphJoin::Starts) => true,
                    // A follower that attached mid-paragraph opens its own
                    // line. The terminal only appends, so a closing mark
                    // already printed stays.
                    Some(ParagraphJoin::Continues | ParagraphJoin::TakesBackClosingMark) => {
                        open_label.is_none()
                    }
                    None => {
                        open_label.as_ref() != Some(&label)
                            || last_segment.elapsed() >= UNMARKED_PARAGRAPH_GAP
                    }
                };
                last_segment = Instant::now();
                if opens {
                    if open_label.is_some() {
                        outln!()?;
                        outln!()?;
                    }
                    out!("{} ", aria_voice::system_transcription::stamp(at_seconds))?;
                    if let Some(label) = &label {
                        out!("{label}: ")?;
                    }
                    out!("{text}")?;
                } else {
                    out!(" {text}")?;
                }
                output::flush()?;
                open_label = Some(label);
            }
            // The terminal only appends, so a merge is a note rather than a
            // rewrite of what is already on screen.
            SystemTranscriptionStage::SpeakerMerged { from, into } => {
                if open_label.is_some() {
                    outln!()?;
                    outln!()?;
                }
                outln!("-- {from} is {into}")?;
                output::flush()?;
                open_label = None;
            }
            SystemTranscriptionStage::FlowChanged(flow) => {
                if open_label.take().is_some() {
                    outln!()?;
                    outln!()?;
                }
                show_flow(flow)?;
            }
            SystemTranscriptionStage::Stopped {
                reason, transcript, ..
            } => {
                ending = Some((Ok(reason), transcript));
                break;
            }
            SystemTranscriptionStage::Failed {
                code, transcript, ..
            } => {
                ending = Some((Err(code), transcript));
                break;
            }
        }
        if output::closed() {
            return Ok(());
        }
    }
    if open_label.is_some() {
        outln!()?;
    }
    // The daemon closed the stream before the session ended.
    let Some((outcome, transcript)) = ending else {
        outln!("-- stopped; transcript: {}", writing.display())?;
        return Ok(());
    };
    let kept = kept(transcript.as_deref());
    match outcome {
        Err(code) => outln!("-- failed: {}; {kept}", code.label())?,
        Ok(StopReason::AutoStop) => outln!("-- {}; {kept}", auto_stopped())?,
        Ok(StopReason::CallEnded) => outln!("-- the call ended, so Aria stopped; {kept}")?,
        Ok(StopReason::Unanswered) => outln!("-- {UNANSWERED}; {kept}")?,
        Ok(StopReason::Asked) => outln!("-- stopped; {kept}")?,
    }
    Ok(())
}

fn kept(transcript: Option<&std::path::Path>) -> String {
    match transcript {
        Some(path) => format!("transcript: {}", path.display()),
        None => NOTHING_KEPT.to_owned(),
    }
}

const NOTHING_KEPT: &str = "nothing was heard, so no transcript was kept";

fn stop(session: &DaemonSession) -> anyhow::Result<()> {
    let stopped = session.system_transcription_stop()?;
    if !stopped.was_running {
        outln!("nothing was transcribing")?;
    } else if stopped.transcript.as_os_str().is_empty() {
        outln!("stopped; {NOTHING_KEPT}")?;
    } else {
        outln!("stopped -> {}", stopped.transcript.display())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcription_that_began_is_no_failure_when_its_status_cannot_be_read() {
        let started = SystemTranscriptionStarted {
            already_running: false,
            transcript: "/tmp/call.txt".into(),
            saving: TranscriptSaving::History,
            speaker_model: SpeakerModel::Installed,
            text_only: None,
            session_id: Arc::from("call"),
        };
        report(&started, Err("the service doesn't answer")).expect("Aria records");
    }
}
