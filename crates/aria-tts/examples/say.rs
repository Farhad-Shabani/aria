use aria_tts::{prelude::*, system::SystemVoice};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let voice = SystemVoice::new()?;
    let text = SpeechText::new("Hello from Aria.")?;
    voice.speak(&text, None, SpeakingRate::standard(), &CancelToken::never())?;
    Ok(())
}
