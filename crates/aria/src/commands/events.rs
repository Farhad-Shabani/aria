use aria_daemon::{
    ChatStage, ChatStageKind, DaemonEvent, DaemonSession, DictationStage, EnrollmentStage,
    SpeechStage, StopReason, SystemTranscriptionStage,
};

use super::{output, runtime_paths};

pub(super) fn run() -> anyhow::Result<()> {
    let paths = runtime_paths()?;
    let events = DaemonSession::connect_at(&paths)?.events()?;
    for event in events {
        let written = match event? {
            DaemonEvent::Dictation(DictationStage::Failed(code)) => {
                outln!("failed {}", code.label())
            }
            DaemonEvent::Dictation(stage) => outln!("{}", stage.label()),
            DaemonEvent::Chat(ChatStage {
                ticket,
                assistant_id,
                kind,
            }) => {
                let assistant_name = assistant_id.name();
                match kind {
                    ChatStageKind::Working(step) => {
                        outln!("chat {ticket} {assistant_name} {step}")
                    }
                    ChatStageKind::Replied(reply) => {
                        outln!(
                            "chat {ticket} {assistant_name} replied {}",
                            reply.text.lines().next().unwrap_or("")
                        )
                    }
                    ChatStageKind::Failed { code, message, .. } => {
                        outln!(
                            "chat {ticket} {assistant_name} failed {}: {message}",
                            code.label()
                        )
                    }
                }
            }
            DaemonEvent::Enrollment(stage) => match stage {
                EnrollmentStage::Recording { index, of } => {
                    outln!("enrollment recording {index}/{of}")
                }
                EnrollmentStage::SampleTaken { index, of } => {
                    outln!("enrollment sample {index}/{of}")
                }
                EnrollmentStage::Failed(code) => {
                    outln!("enrollment failed {}", code.label())
                }
                stage => outln!("enrollment {}", stage.label()),
            },
            DaemonEvent::Speech(stage) => match stage {
                SpeechStage::Synthesizing => outln!("speech synthesizing"),
                SpeechStage::Speaking => outln!("speech speaking"),
                SpeechStage::Spoken => outln!("speech spoken"),
                SpeechStage::Stopped => outln!("speech stopped"),
                SpeechStage::Cancelled => outln!("speech cancelled"),
                SpeechStage::Failed(code) => outln!("speech failed {}", code.label()),
            },
            DaemonEvent::SystemTranscription(session) => match session.stage {
                SystemTranscriptionStage::Started { .. } => {
                    outln!("transcription started")
                }
                SystemTranscriptionStage::SegmentTranscribed { text, speaker, .. } => {
                    match speaker.label() {
                        Some(label) => outln!("transcription segment [{label}] {text}"),
                        None => outln!("transcription segment {text}"),
                    }
                }
                SystemTranscriptionStage::LinesRevised { from, lines } => {
                    outln!("transcription revised {} lines from {from}", lines.len())
                }
                SystemTranscriptionStage::SpeakerMerged { from, into } => {
                    outln!("transcription merged {from} -> {into}")
                }
                SystemTranscriptionStage::Stopped {
                    reason: StopReason::Asked,
                    ..
                } => {
                    outln!("transcription stopped")
                }
                SystemTranscriptionStage::Stopped {
                    reason: StopReason::AutoStop,
                    ..
                } => {
                    outln!("transcription stopped itself: no speech")
                }
                SystemTranscriptionStage::Stopped {
                    reason: StopReason::CallEnded,
                    ..
                } => {
                    outln!("transcription stopped: the call ended")
                }
                SystemTranscriptionStage::Stopped {
                    reason: StopReason::Unanswered,
                    ..
                } => {
                    outln!("transcription stopped itself: no answer")
                }
                SystemTranscriptionStage::FlowChanged(flow) => {
                    let paused = if flow.is_paused { " paused" } else { "" };
                    let asks = flow.question.map_or("", |_| " asks");
                    outln!("transcription flow{paused}{asks}")
                }
                SystemTranscriptionStage::Failed { code, .. } => {
                    outln!("transcription failed {}", code.label())
                }
            },
            DaemonEvent::Settings(status) => outln!("{}", settings_line(&status)),
        };
        written?;
        if output::closed() {
            return Ok(());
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
