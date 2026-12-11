use aria_stt::{prelude::*, whisper::Whisper};

const USAGE: &str = "usage: transcribe_file MODEL_FILE AUDIO.wav";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args_os().skip(1);
    let model = arguments.next().ok_or(USAGE)?;
    let audio = arguments.next().ok_or(USAGE)?;

    let transcription = Transcription::streaming(Whisper::load(model)?);
    let transcript = transcription.transcribe_file(audio)?;
    println!("{}", transcript.as_str());
    Ok(())
}
