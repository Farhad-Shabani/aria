use aria_tts::{kokoro::Kokoro, prelude::*};

const USAGE: &str = "usage: kokoro_wav MODEL_FILE VOICES_FILE";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args_os().skip(1);
    let model = arguments.next().ok_or(USAGE)?;
    let voices = arguments.next().ok_or(USAGE)?;

    let speech = Synthesis::new(Kokoro::load(model, voices)?);
    let text = SpeechText::new("Hello from Aria.")?;
    let clip = speech.start(&text)?.into_clip()?;
    aria_kit::audio::write_wav("hello.wav", &clip)?;
    println!("Wrote hello.wav");
    Ok(())
}
