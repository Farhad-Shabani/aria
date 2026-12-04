use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_daemon::{
    DaemonSession, ParagraphJoin, SpeakerModel, SystemTranscriptionFollow,
    SystemTranscriptionStage, TranscriptSaving,
};
use clap::Subcommand;

use super::runtime_paths;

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
            match status.error {
                _ if status.running => {
                    println!("transcribing -> {}", status.transcript.display());
                }
                None => println!("not transcribing"),
                Some(failure) => {
                    println!("not transcribing; the last transcription failed: {failure}");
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
    println!("{already}transcribing -> {}", started.transcript.display());
    let unsaved = match started.saving {
        TranscriptSaving::HistoryOff => Some("history is off"),
        TranscriptSaving::HistoryFull => Some("transcription history is full"),
        TranscriptSaving::History | TranscriptSaving::Output => None,
    };
    if let Some(reason) = unsaved {
        println!("unsaved because {reason}; open Aria to save or discard it when it ends");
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

/// From a daemon that marks no paragraphs, a wait this long between
/// segments opens a new line.
const UNMARKED_PARAGRAPH_GAP: Duration = Duration::from_secs(3);

/// Streams the running session's segments here as they finalize, until
/// Ctrl-C or stop. Labels are the tentative live ones; the transcript
/// file's final rewrite may settle on others.
fn print_transcript(follow: SystemTranscriptionFollow) -> anyhow::Result<()> {
    let transcript_path = follow.transcript.display().to_string();

    // The stamp is the recording's own clock, so it reads the same as the
    // file however late this attached.
    // The open paragraph's label; `None` while none is open.
    let mut open_label: Option<Option<Arc<str>>> = None;
    let mut last_segment = Instant::now();
    let mut failure = None;
    for stage in follow {
        match stage? {
            SystemTranscriptionStage::Started { .. } => {}
            SystemTranscriptionStage::SegmentTranscribed {
                text,
                label,
                at_seconds,
                paragraph_join,
            } => {
                let mut stdout = std::io::stdout().lock();
                let opens = match paragraph_join {
                    Some(ParagraphJoin::Starts) => true,
                    // A follower that attached mid-paragraph opens its own
                    // line. The terminal only appends, so a closing mark
                    // already printed stays.
                    Some(ParagraphJoin::Continues | ParagraphJoin::ContinuesPastClosingMark) => {
                        open_label.is_none()
                    }
                    // From a daemon that does not say, a speaker change or
                    // a long wait opens a line.
                    None => {
                        open_label.as_ref() != Some(&label)
                            || last_segment.elapsed() >= UNMARKED_PARAGRAPH_GAP
                    }
                };
                last_segment = Instant::now();
                if opens {
                    if open_label.is_some() {
                        writeln!(stdout)?;
                        writeln!(stdout)?;
                    }
                    write!(
                        stdout,
                        "{} ",
                        aria_voice::system_transcription::stamp(at_seconds)
                    )?;
                    if let Some(label) = &label {
                        write!(stdout, "{label}: ")?;
                    }
                    write!(stdout, "{text}")?;
                } else {
                    write!(stdout, " {text}")?;
                }
                stdout.flush()?;
                open_label = Some(label);
            }
            // The terminal only appends, so a correction is a note rather
            // than a rewrite of what is already on screen. The file is where
            // the old name actually changes.
            SystemTranscriptionStage::SpeakerMerged { from, into } => {
                let mut stdout = std::io::stdout().lock();
                if open_label.is_some() {
                    writeln!(stdout)?;
                    writeln!(stdout)?;
                }
                writeln!(stdout, "-- {from} is {into}")?;
                stdout.flush()?;
                open_label = None;
            }
            SystemTranscriptionStage::Stopped => break,
            SystemTranscriptionStage::Failed(code) => {
                failure = Some(code);
                break;
            }
        }
    }
    if open_label.is_some() {
        println!();
    }
    match failure {
        Some(code) => println!("-- failed: {}; transcript: {transcript_path}", code.label()),
        None => println!("-- stopped; transcript: {transcript_path}"),
    }
    Ok(())
}

fn stop(session: &DaemonSession) -> anyhow::Result<()> {
    let stopped = session.system_transcription_stop()?;
    if stopped.was_running {
        println!("stopped -> {}", stopped.transcript.display());
    } else {
        println!("nothing was transcribing");
    }
    Ok(())
}
