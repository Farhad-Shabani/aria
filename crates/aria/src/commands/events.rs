use std::io::Write;

use aria_daemon::{
    ChatStage, ChatStageKind, DaemonEvent, DaemonSession, DictationStage, EnrollmentStage,
    SpeechStage, StopReason, SystemTranscriptionStage,
};

use super::runtime_paths;

pub(super) fn run() -> anyhow::Result<()> {
    let paths = runtime_paths()?;
    let events = DaemonSession::connect_at(&paths)?.events()?;
    let mut stdout = std::io::stdout();
    for event in events {
        let written = match event? {
            DaemonEvent::Dictation(DictationStage::Failed(code)) => {
                writeln!(stdout, "failed {}", code.label())
            }
            DaemonEvent::Dictation(stage) => writeln!(stdout, "{}", stage.label()),
            DaemonEvent::Chat(ChatStage {
                ticket,
                assistant_id,
                kind,
            }) => {
                let assistant_name = assistant_id.name();
                match kind {
                    ChatStageKind::Working(step) => {
                        writeln!(stdout, "chat {ticket} {assistant_name} {step}")
                    }
                    ChatStageKind::Replied(reply) => {
                        writeln!(
                            stdout,
                            "chat {ticket} {assistant_name} replied {}",
                            reply.text.lines().next().unwrap_or("")
                        )
                    }
                    ChatStageKind::Failed { code, message } => {
                        writeln!(
                            stdout,
                            "chat {ticket} {assistant_name} failed {}: {message}",
                            code.label()
                        )
                    }
                }
            }
            DaemonEvent::Enrollment(stage) => match stage {
                EnrollmentStage::Recording { index, of } => {
                    writeln!(stdout, "enrollment recording {index}/{of}")
                }
                EnrollmentStage::SampleTaken { index, of } => {
                    writeln!(stdout, "enrollment sample {index}/{of}")
                }
                EnrollmentStage::Failed(code) => {
                    writeln!(stdout, "enrollment failed {}", code.label())
                }
                stage => writeln!(stdout, "enrollment {}", stage.label()),
            },
            DaemonEvent::Speech(stage) => match stage {
                SpeechStage::Synthesizing => writeln!(stdout, "speech synthesizing"),
                SpeechStage::Speaking => writeln!(stdout, "speech speaking"),
                SpeechStage::Spoken => writeln!(stdout, "speech spoken"),
                SpeechStage::Stopped => writeln!(stdout, "speech stopped"),
                SpeechStage::Cancelled => writeln!(stdout, "speech cancelled"),
                SpeechStage::Failed(code) => writeln!(stdout, "speech failed {}", code.label()),
            },
            DaemonEvent::SystemTranscription(stage) => match stage {
                SystemTranscriptionStage::Started { .. } => {
                    writeln!(stdout, "transcription started")
                }
                SystemTranscriptionStage::SegmentTranscribed { text, speaker, .. } => {
                    match speaker.label() {
                        Some(label) => writeln!(stdout, "transcription segment [{label}] {text}"),
                        None => writeln!(stdout, "transcription segment {text}"),
                    }
                }
                SystemTranscriptionStage::LinesRevised { from, lines } => {
                    writeln!(
                        stdout,
                        "transcription revised {} lines from {from}",
                        lines.len()
                    )
                }
                SystemTranscriptionStage::SpeakerMerged { from, into } => {
                    writeln!(stdout, "transcription merged {from} -> {into}")
                }
                SystemTranscriptionStage::Stopped {
                    reason: StopReason::Asked,
                    ..
                } => {
                    writeln!(stdout, "transcription stopped")
                }
                SystemTranscriptionStage::Stopped {
                    reason: StopReason::AutoStop,
                    ..
                } => {
                    writeln!(stdout, "transcription stopped itself: no speech")
                }
                SystemTranscriptionStage::Failed { code, .. } => {
                    writeln!(stdout, "transcription failed {}", code.label())
                }
            },
            DaemonEvent::Settings(status) => writeln!(stdout, "{}", settings_line(&status)),
        };
        match written {
            Ok(()) => {}
            // A closed pipe is the reader saying it has seen enough.
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// One line per status: the fault, else what waits for a restart, else ok.
fn settings_line(status: &aria_settings::SettingsStatus) -> String {
    if let Some(fault) = &status.fault {
        return format!("settings invalid: {fault}");
    }
    let mut line = "settings ok".to_owned();
    if !status.restart_required.is_empty() {
        line.push_str(&format!(
            "; restart for {}",
            status.restart_required.join(", ")
        ));
    }
    if !status.reverted.is_empty() {
        line.push_str(&format!(
            "; an editor reverted {}",
            status.reverted.join(", ")
        ));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use aria_settings::{Position, SettingsFault, SettingsStatus};

    #[test]
    fn an_invalid_file_reads_as_the_place_then_the_fault() {
        let status = |position| SettingsStatus {
            fault: Some(SettingsFault {
                message: "unknown key stt.nope".to_owned(),
                position,
            }),
            ..SettingsStatus::default()
        };

        assert_eq!(
            settings_line(&status(Some(Position { line: 3, column: 5 }))),
            "settings invalid: line 3, column 5: unknown key stt.nope"
        );
        assert_eq!(
            settings_line(&status(None)),
            "settings invalid: unknown key stt.nope"
        );
    }
}
