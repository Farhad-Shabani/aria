use aria_stt::{prelude::*, whisper::Whisper};

const USAGE: &str = "usage: record MODEL_FILE";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::args_os().nth(1).ok_or(USAGE)?;
    let transcription = Transcription::streaming(Whisper::load(model)?);
    let session = Session::microphone(&transcription, &Language::Automatic)?;

    println!("Speak, then press Enter.");
    std::io::stdin().read_line(&mut String::new())?;

    println!("{}", session.finish()?.as_str());
    Ok(())
}
