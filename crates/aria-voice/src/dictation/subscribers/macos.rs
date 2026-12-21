//! Feedback for a person at the machine: a press you can hear start, finish,
//! and fail. A failure reads in the status pill, which already follows the
//! press.

use std::sync::Arc;

use crate::dictation::{DictationStage, RecordingOrigin};
use aria_kit::audio::Clip;
use aria_platform::feedback::{self, SYSTEM_SOUNDS};
use aria_primitives::error_chain;
use aria_settings::rpc::RpcErrorCode;

/// The cues, read once from the system sounds. One that did not read stays
/// silent; the press goes on without it.
pub(super) struct MacosFeedback {
    start: Option<Arc<Clip>>,
    stop: Option<Arc<Clip>>,
    error: Option<Arc<Clip>>,
}

impl MacosFeedback {
    pub(super) fn load() -> Self {
        Self {
            start: load_cue(Cue::Start),
            stop: load_cue(Cue::Stop),
            error: load_cue(Cue::Error),
        }
    }

    pub(super) fn observe(&self, stage: &DictationStage) {
        let Some(cue) = Cue::for_stage(stage) else {
            return;
        };
        if let Some(clip) = self.clip(cue) {
            feedback::play_clip("dictation-cue", Arc::clone(clip));
        }
    }

    fn clip(&self, cue: Cue) -> Option<&Arc<Clip>> {
        match cue {
            Cue::Start => self.start.as_ref(),
            Cue::Stop => self.stop.as_ref(),
            Cue::Error => self.error.as_ref(),
        }
    }
}

fn load_cue(cue: Cue) -> Option<Arc<Clip>> {
    match feedback::read_caf(cue.sound_path()) {
        Ok(clip) => Some(Arc::new(clip)),
        Err(error) => {
            tracing::warn!(
                error = %error_chain(&error),
                ?cue,
                "a dictation cue will stay silent"
            );
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cue {
    Start,
    Stop,
    Error,
}

impl Cue {
    fn for_stage(stage: &DictationStage) -> Option<Self> {
        match stage {
            DictationStage::Recording {
                origin: RecordingOrigin::Local,
                ..
            } => Some(Self::Start),
            // A focus change, a switched-off app, or no text field is an
            // ending, not a failure.
            DictationStage::Delivered { .. }
            | DictationStage::Failed {
                code: RpcErrorCode::DeliveryTargetChanged
                | RpcErrorCode::DeliveryInterrupted
                | RpcErrorCode::ApplicationExcluded
                | RpcErrorCode::NoTextField,
                ..
            } => Some(Self::Stop),
            DictationStage::Failed { .. } => Some(Self::Error),
            // The device that records it tells the person it started.
            DictationStage::Recording {
                origin: RecordingOrigin::Remote(_),
                ..
            }
            // The start cue played at the press.
            | DictationStage::Capturing { .. }
            | DictationStage::Vocabulary { .. }
            | DictationStage::Loudness { .. }
            | DictationStage::Transcribing
            | DictationStage::Delivering
            | DictationStage::SegmentTranscribed { .. }
            | DictationStage::SegmentDelivered
            | DictationStage::SegmentQueued
            | DictationStage::SpeakerChanged(..)
            // The overlay shows it; the stop cue already played.
            | DictationStage::ReturnDropped
            | DictationStage::Undone { .. }
            | DictationStage::UndoRefused { .. }
            | DictationStage::Cancelled => None,
        }
    }

    fn sound_file(self) -> &'static str {
        match self {
            Self::Start => "begin_record.caf",
            Self::Stop => "end_record.caf",
            Self::Error => "mic_unmute_fail.caf",
        }
    }

    fn sound_path(self) -> String {
        format!("{SYSTEM_SOUNDS}/{}", self.sound_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_ending_and_the_start_have_their_cue() {
        let stages = [
            (
                DictationStage::Recording {
                    id: crate::dictation::RecordingId(1),
                    origin: crate::dictation::RecordingOrigin::Local,
                    delivery: aria_settings::DeliveryMode::Complete,
                    route: crate::dictation::TranscriptRoute::Deliver,
                },
                Cue::Start,
            ),
            (
                DictationStage::Delivered {
                    outcome: None,
                    words: 0,
                    recording_issue: None,
                },
                Cue::Stop,
            ),
            (
                DictationStage::ended_by(RpcErrorCode::CaptureFailed, None),
                Cue::Error,
            ),
            (
                DictationStage::ended_by(RpcErrorCode::DeliveryInterrupted, None),
                Cue::Stop,
            ),
            (
                DictationStage::ended_by(RpcErrorCode::DeliveryTargetChanged, None),
                Cue::Stop,
            ),
            (
                DictationStage::ended_by(RpcErrorCode::ApplicationExcluded, None),
                Cue::Stop,
            ),
        ];
        for (stage, cue) in stages {
            assert_eq!(Cue::for_stage(&stage), Some(cue));
        }
        assert_eq!(Cue::for_stage(&DictationStage::Cancelled), None);
        assert_eq!(Cue::for_stage(&DictationStage::Transcribing), None);
    }

    #[test]
    fn a_remote_recording_starts_without_a_cue() {
        let remote = DictationStage::Recording {
            id: crate::dictation::RecordingId(1),
            origin: RecordingOrigin::Remote(None),
            delivery: aria_settings::DeliveryMode::Complete,
            route: crate::dictation::TranscriptRoute::Deliver,
        };

        assert_eq!(Cue::for_stage(&remote), None);
    }

    #[test]
    fn every_cue_file_reads_as_a_clip() {
        for cue in [Cue::Start, Cue::Stop, Cue::Error] {
            let clip = feedback::read_caf(cue.sound_path())
                .unwrap_or_else(|error| panic!("{cue:?} reads: {error}"));
            assert_eq!(clip.sample_rate(), 44_100, "{cue:?}");
            assert!(!clip.samples().is_empty(), "{cue:?}");
        }
    }
}
