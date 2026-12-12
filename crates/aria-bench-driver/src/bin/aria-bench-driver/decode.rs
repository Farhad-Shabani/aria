use std::path::Path;

use aria_bench_driver::Outcome;
use aria_bench_driver::stepped::{Step, Stepped};
use aria_kit::audio::{CaptureError, RecordingReader};
use aria_kit::primitives::error_chain;
use aria_voice::stt::{
    Language, Recognizer, Streaming, Transcript, TranscriptUpdate, Transcription,
    TranscriptionError, Whole,
};

use crate::engine;

pub(crate) enum Decoder {
    Model(Transcription<Box<dyn Recognizer>, Whole>),
    Stream {
        transcription: Transcription<Stepped<Box<dyn Recognizer>>, Streaming>,
        step: Step,
        stride: usize,
    },
}

impl Decoder {
    pub(crate) fn model(recognizer: Box<dyn Recognizer>) -> Self {
        Self::Model(Transcription::complete(recognizer))
    }

    /// Advancing on decode completion makes the input independent of machine speed.
    pub(crate) fn stream(recognizer: Box<dyn Recognizer>, plan: engine::StreamPlan) -> Self {
        let step = Step::default();
        Self::Stream {
            transcription: Transcription::stream(
                plan.stream,
                Stepped::new(recognizer, step.clone()),
            ),
            step,
            stride: plan.stride,
        }
    }

    pub(crate) fn decode(&self, audio: &Path, language: &Language) -> (String, Outcome) {
        let mut finalized = Vec::new();
        match self.heard(audio, language, &mut finalized) {
            Ok(transcript) => (transcript.into_text(), Outcome::Heard),
            Err(DecodeError::Transcription(TranscriptionError::NoSpeech)) => {
                (String::new(), Outcome::NoSpeech)
            }
            Err(failure) => (finalized.join(" "), Outcome::Failed(error_chain(&failure))),
        }
    }

    fn heard(
        &self,
        audio: &Path,
        language: &Language,
        finalized: &mut Vec<String>,
    ) -> Result<Transcript, DecodeError> {
        let mut recording = RecordingReader::from_wav_file(audio)?;
        match self {
            Self::Model(transcription) => Ok(transcription.transcribe(&mut recording, language)?),
            Self::Stream {
                transcription,
                step,
                stride,
            } => {
                recording.fill()?;
                let (mut recording, _armed) = step.replay(recording.samples().to_vec(), *stride);
                let mut operation = transcription.start(language)?;
                while let Some(update) = operation.next(&mut recording, false)? {
                    if let TranscriptUpdate::Finalized(segment) = update {
                        finalized.push(segment.as_str().to_owned());
                    }
                }
                Ok(operation.finish(&mut recording)?)
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum DecodeError {
    #[error(transparent)]
    Transcription(#[from] TranscriptionError),
    #[error(transparent)]
    Capture(#[from] CaptureError),
}

#[cfg(test)]
mod tests {
    use aria_kit::audio::fixture_of;

    use super::*;
    use crate::scripted::{Scripted, plan};

    #[test]
    fn a_whole_decode_is_heard_and_a_silent_one_heard_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let audio = fixture_of(directory.path(), 16_000);

        let heard =
            Decoder::model(Scripted::hearing("hello world")).decode(&audio, &Language::Automatic);
        let silent = Decoder::model(Scripted::hearing("")).decode(&audio, &Language::Automatic);

        assert_eq!(heard, ("hello world".to_owned(), Outcome::Heard));
        assert_eq!(silent, (String::new(), Outcome::NoSpeech));
    }

    #[test]
    fn an_entry_that_cannot_be_read_fails_without_text() {
        let directory = tempfile::tempdir().unwrap();
        let decoder = Decoder::model(Scripted::hearing("hello"));

        let (text, outcome) =
            decoder.decode(&directory.path().join("absent.wav"), &Language::Automatic);

        assert_eq!(text, "");
        assert!(matches!(outcome, Outcome::Failed(_)));
    }

    #[test]
    fn a_stream_is_heard_through_its_stepped_replay() {
        let directory = tempfile::tempdir().unwrap();
        let audio = fixture_of(directory.path(), 3 * 16_000);
        let decoder = Decoder::stream(Scripted::hearing("hello world"), plan());

        let heard = decoder.decode(&audio, &Language::Automatic);

        assert_eq!(heard, ("hello world".to_owned(), Outcome::Heard));
    }

    #[test]
    fn a_stream_that_fails_keeps_the_text_it_finalized() {
        let directory = tempfile::tempdir().unwrap();
        let audio = fixture_of(directory.path(), 30 * 16_000);
        let stride = plan().stride;
        let decodes_before_end = 30 * 16_000 / stride;
        let decoder = Decoder::stream(
            Scripted::failing_from("hello world", decodes_before_end - 1),
            plan(),
        );

        let (text, outcome) = decoder.decode(&audio, &Language::Automatic);

        assert!(matches!(outcome, Outcome::Failed(_)));
        assert!(text.contains("hello world"), "kept {text:?}");
    }
}
