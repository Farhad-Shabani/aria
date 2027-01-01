use aria_stt::{prelude::*, whisper::Whisper};

const USAGE: &str = "usage: live MODEL_FILE";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::args_os().nth(1).ok_or(USAGE)?;
    let transcription = Transcription::streaming(Whisper::load(model)?);
    let mut microphone = Microphone::open()?;
    let (recording, _stopper) = microphone.record(RecordingMode::StopOnSilence {
        trailing_silence: Default::default(),
        hears_whispers: true,
    })?;
    let mut session = Session::over(&transcription, &Language::Automatic, recording)?;

    while let Some(segment) = session.next_finalized()? {
        println!("{}", segment.as_str());
    }
    println!("Complete: {}", session.finish()?.as_str());
    Ok(())
}
