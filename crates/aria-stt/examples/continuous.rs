use std::time::Duration;

use aria_kit::audio::{SilenceDuration, pcm16_from_f32};
use aria_kit::voice_activity::{
    Boundary, Endpointer, LEAD_IN_FRAMES, SileroVad, VoiceActivityDetector,
};
use aria_stt::{prelude::*, whisper::Whisper};

const USAGE: &str = "usage: continuous MODEL_FILE";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::args_os().nth(1).ok_or(USAGE)?;
    let transcription = Transcription::complete(Whisper::load(model)?);
    let mut microphone = Microphone::builder()
        .maximum_duration(Duration::from_secs(60 * 60))
        .open()?;
    let (mut recording, _stopper) = microphone.record(RecordingMode::UntilStopped)?;
    let mut endpointer = Endpointer::new(SileroVad::load()?, SilenceDuration::default());
    let frame = SileroVad::FRAME_SAMPLES as u64;
    let lead_in = LEAD_IN_FRAMES as u64 * frame;
    let (mut heard, mut opened) = (0, None);

    while recording.fill_through(heard + 1)? {
        let batch: Vec<i16> = recording
            .span(heard..recording.held_to())
            .iter()
            .copied()
            .map(pcm16_from_f32)
            .collect();
        heard = recording.held_to();
        for boundary in endpointer.push(&batch)? {
            match boundary {
                Boundary::Start(at) => opened = Some(at.saturating_sub(lead_in)),
                Boundary::End(at) => {
                    let from = opened.take().ok_or("an utterance ends after it starts")?;
                    let mut utterance = RecordingReader::from_samples(recording.span(from..at));
                    match transcription.transcribe(&mut utterance, &Language::Automatic) {
                        Ok(text) => println!("{}", text.as_str()),
                        Err(TranscriptionError::NoSpeech) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        // Keep the open utterance, and enough audio for one that starts next.
        recording.release_before(opened.unwrap_or(heard.saturating_sub(lead_in + frame)));
    }
    Ok(())
}
