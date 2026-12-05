use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_daemon::{
    DaemonSession, ParagraphJoin, SpeakerModel, SystemTranscriptionFollow,
    SystemTranscriptionStage, TranscriptSaving,
};
use aria_voice::system_transcription::{TranscriptLine, stamp};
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

/// Streams the running session's lines here as they set, until Ctrl-C or
/// stop. The transcript file may settle on other speakers later.
fn print_transcript(follow: SystemTranscriptionFollow) -> anyhow::Result<()> {
    let transcript_path = follow.transcript.display().to_string();

    let mut printed = Printed::new();
    let mut failure = None;
    for stage in follow {
        match stage? {
            SystemTranscriptionStage::Stopped => break,
            SystemTranscriptionStage::Failed(code) => {
                failure = Some(code);
                break;
            }
            stage => {
                let text = printed.hear(stage);
                if !text.is_empty() {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(text.as_bytes())?;
                    stdout.flush()?;
                }
            }
        }
    }
    if printed.open {
        println!();
    }
    match failure {
        Some(code) => println!("-- failed: {}; transcript: {transcript_path}", code.label()),
        None => println!("-- stopped; transcript: {transcript_path}"),
    }
    Ok(())
}

/// The transcript's set lines, as printed. A terminal only appends, so text
/// waits off screen until it sets.
struct Printed {
    last: Option<PrintedLine>,
    /// Whether the terminal's last row still ends on the last line. A note
    /// printed under it means it does not.
    open: bool,
    /// When the last segment with its speaker arrived.
    heard: Instant,
}

struct PrintedLine {
    number: u32,
    label: Option<Arc<str>>,
    text: String,
}

impl Printed {
    fn new() -> Self {
        Self {
            last: None,
            open: false,
            heard: Instant::now(),
        }
    }

    /// What `stage` adds to the terminal.
    fn hear(&mut self, stage: SystemTranscriptionStage) -> String {
        match stage {
            SystemTranscriptionStage::SegmentTranscribed {
                tentative_speaker: true,
                ..
            }
            | SystemTranscriptionStage::Started { .. }
            | SystemTranscriptionStage::Stopped
            | SystemTranscriptionStage::Failed(_) => String::new(),
            SystemTranscriptionStage::SegmentTranscribed {
                text,
                label,
                at_seconds,
                paragraph_join,
                line,
                tentative_speaker: false,
            } => self.segment(&text, label, at_seconds, paragraph_join, line),
            SystemTranscriptionStage::LinesRevised { from, lines } => (from..)
                .zip(&lines)
                .take_while(|(_, line)| !line.tentative_speaker)
                .map(|(number, line)| self.line(number, line))
                .collect(),
            // A correction is a note rather than a rewrite of what is
            // already on screen.
            SystemTranscriptionStage::SpeakerMerged { from, into } => {
                let gap = self.gap();
                self.open = false;
                format!("{gap}-- {from} is {into}\n")
            }
        }
    }

    /// A segment that arrived with its speaker.
    fn segment(
        &mut self,
        text: &str,
        label: Option<Arc<str>>,
        at_seconds: u64,
        join: Option<ParagraphJoin>,
        line: Option<u32>,
    ) -> String {
        let continues = match join {
            Some(ParagraphJoin::Starts) => false,
            // A closing mark already printed stays.
            Some(ParagraphJoin::Continues | ParagraphJoin::TakesBackClosingMark) => true,
            None => {
                self.last.as_ref().is_some_and(|last| last.label == label)
                    && self.heard.elapsed() < UNMARKED_PARAGRAPH_GAP
            }
        };
        self.heard = Instant::now();
        // A follower that attached mid-paragraph opens its own line, and so
        // does one whose row a note ended.
        if continues
            && self.open
            && let Some(last) = &mut self.last
            && line.is_none_or(|line| line == last.number)
        {
            last.text.push(' ');
            last.text.push_str(text);
            return format!(" {text}");
        }
        let next = self.last.as_ref().map_or(0, |last| last.number + 1);
        self.open_line(line.unwrap_or(next), at_seconds, label, text)
    }

    /// A line as the daemon holds it now. Only the last line printed can
    /// have changed: it grows, and may lose the mark that closed it.
    fn line(&mut self, number: u32, line: &TranscriptLine) -> String {
        if let Some(last) = &mut self.last {
            if number < last.number {
                return String::new();
            }
            let kept = common_prefix(&last.text, &line.text);
            if number == last.number && last.text[kept..].chars().count() <= 1 {
                let added = &line.text[kept..];
                last.text = line.text.to_string();
                if added.is_empty() || self.open {
                    return added.to_owned();
                }
                self.open = true;
                let label = label_prefix(line.label.as_deref());
                return format!("{} {label}{}", stamp(line.at_seconds), added.trim_start());
            }
        }
        self.open_line(number, line.at_seconds, line.label.clone(), &line.text)
    }

    fn open_line(
        &mut self,
        number: u32,
        at_seconds: u64,
        label: Option<Arc<str>>,
        text: &str,
    ) -> String {
        let row = format!(
            "{}{} {}{text}",
            self.gap(),
            stamp(at_seconds),
            label_prefix(label.as_deref())
        );
        self.last = Some(PrintedLine {
            number,
            label,
            text: text.to_owned(),
        });
        self.open = true;
        row
    }

    /// What sets a new row apart from a line still open above it.
    fn gap(&self) -> &'static str {
        if self.open { "\n\n" } else { "" }
    }
}

fn label_prefix(label: Option<&str>) -> String {
    label.map(|label| format!("{label}: ")).unwrap_or_default()
}

/// How many bytes `a` and `b` share from their start.
fn common_prefix(a: &str, b: &str) -> usize {
    let differs = a
        .char_indices()
        .zip(b.chars())
        .find(|((_, in_a), in_b)| in_a != in_b);
    differs.map_or(a.len().min(b.len()), |((at, _), _)| at)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn line(at_seconds: u64, speaker: Option<u32>, text: &str) -> TranscriptLine {
        TranscriptLine {
            at_seconds,
            label: speaker.map(|number| Arc::from(format!("Speaker {number}"))),
            text: Arc::from(text),
            tentative_speaker: speaker.is_none(),
        }
    }

    fn revised(from: u32, lines: &[TranscriptLine]) -> SystemTranscriptionStage {
        SystemTranscriptionStage::LinesRevised {
            from,
            lines: lines.to_vec(),
        }
    }

    #[test]
    fn text_prints_once_it_has_its_speaker() {
        let mut printed = Printed::new();
        let waiting = SystemTranscriptionStage::SegmentTranscribed {
            text: Arc::from("One."),
            label: None,
            at_seconds: 0,
            paragraph_join: Some(ParagraphJoin::Starts),
            line: Some(0),
            tentative_speaker: true,
        };

        assert_eq!(printed.hear(waiting), "");
        assert_eq!(
            printed.hear(revised(
                0,
                &[line(0, Some(1), "One."), line(5, None, "Two.")]
            )),
            "[00:00:00] Speaker 1: One."
        );
        assert_eq!(
            printed.hear(revised(
                0,
                &[line(0, Some(1), "One."), line(5, Some(2), "Two.")]
            )),
            "\n\n[00:00:05] Speaker 2: Two.",
            "a line already printed is not printed again"
        );
    }

    #[test]
    fn a_line_that_grows_prints_only_what_it_gained() {
        let mut printed = Printed::new();
        printed.hear(revised(0, &[line(0, Some(1), "Hello.")]));

        assert_eq!(
            printed.hear(revised(0, &[line(0, Some(1), "Hello world.")])),
            " world.",
            "the mark the daemon took back stays on screen"
        );
    }

    #[test]
    fn a_line_that_grows_under_a_note_starts_a_row_of_its_own() {
        let mut printed = Printed::new();
        printed.hear(revised(0, &[line(0, Some(2), "Hello")]));
        let merged = SystemTranscriptionStage::SpeakerMerged {
            from: Arc::from("Speaker 2"),
            into: Arc::from("Speaker 1"),
        };

        assert_eq!(printed.hear(merged), "\n\n-- Speaker 2 is Speaker 1\n");
        assert_eq!(
            printed.hear(revised(0, &[line(0, Some(2), "Hello again")])),
            "[00:00:00] Speaker 2: again"
        );
    }
}
