use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_daemon::{
    AUTO_STOP, DaemonSession, Ended, ParagraphJoin, SpeakerModel, StopReason,
    SystemTranscriptionFollow, SystemTranscriptionStage, TranscriptSaving,
};
use clap::Subcommand;

use super::{output, runtime_paths};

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
    },
    /// Print the running transcript as it grows
    Follow,
    /// Stop transcribing
    Stop,
    /// Report whether Transcription is running and where it writes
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
        TranscribeCommand::Start { output, follow } => {
            start(&session, output)?;
            if follow {
                print_transcript(session.follow_system_transcription()?)?;
            }
            Ok(())
        }
        TranscribeCommand::Follow => {
            let follow = session.follow_system_transcription()?;
            warn_unlabeled(follow.speaker_model);
            print_transcript(follow)
        }
        TranscribeCommand::Stop => stop(&session),
        TranscribeCommand::Status => {
            let status = session.system_transcription_status()?;
            match status.ended {
                _ if status.running => {
                    outln!("transcribing -> {}", status.transcript.display())?;
                }
                Some(Ended::Stopped(StopReason::AutoStop)) => {
                    outln!(
                        "not transcribing; the last transcription {}",
                        auto_stopped()
                    )?;
                }
                Some(Ended::Stopped(StopReason::Asked)) | None => outln!("not transcribing")?,
                Some(Ended::Failed(failure)) => {
                    outln!("not transcribing; the last transcription failed: {failure}")?;
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        TranscribeCommand::Toggle { output } => {
            if session.system_transcription_status()?.running {
                stop(&session)
            } else {
                start(&session, output)
            }
        }
    }
}

fn start(session: &DaemonSession, output: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let started = session.system_transcription_start(output)?;
    let already = if started.already_running {
        "already "
    } else {
        ""
    };
    outln!("{already}transcribing -> {}", started.transcript.display())?;
    let unsaved = match started.saving {
        TranscriptSaving::HistoryOff => Some("history is off"),
        TranscriptSaving::HistoryFull => Some("transcription history is full"),
        TranscriptSaving::History | TranscriptSaving::Output => None,
    };
    if let Some(reason) = unsaved {
        outln!("unsaved because {reason}; open Aria to save or discard it when it ends")?;
    }
    warn_unlabeled(started.speaker_model);
    Ok(())
}

fn warn_unlabeled(speaker_model: SpeakerModel) {
    if speaker_model == SpeakerModel::Missing {
        eprintln!(
            "speakers stay unlabeled: no speaker model at `speaker.model`; \
             run `aria models download speaker`, or fix the path"
        );
    }
}

fn auto_stopped() -> String {
    format!(
        "stopped itself after {} minutes without speech",
        AUTO_STOP.as_secs() / 60
    )
}

/// From a daemon that marks no paragraphs, a wait this long between
/// segments opens a new line.
const UNMARKED_PARAGRAPH_GAP: Duration = Duration::from_secs(3);

/// Streams the running session's segments here as they finalize, until
/// Ctrl-C or stop. Labels are the speaker tracker's as each segment
/// arrives. The transcript file may settle on others.
fn print_transcript(follow: SystemTranscriptionFollow) -> anyhow::Result<()> {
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
            SystemTranscriptionStage::Stopped { reason, transcript } => {
                ending = Some((Ok(reason), transcript));
                break;
            }
            SystemTranscriptionStage::Failed { code, transcript } => {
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
