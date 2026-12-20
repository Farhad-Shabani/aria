use aria_stt::{prelude::*, whisper::Whisper};

const USAGE: &str = "usage: transcribe [--english] MODEL_FILE AUDIO.wav [VOCABULARY_TERM ...]";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args_os().skip(1).peekable();
    let language = match arguments.next_if(|argument| argument == "--english") {
        Some(_) => Language::ENGLISH,
        None => Language::Automatic,
    };
    let model = arguments.next().ok_or(USAGE)?;
    let audio = arguments.next().ok_or(USAGE)?;
    let terms = arguments
        .map(|term| {
            term.into_string()
                .map_err(|_| "vocabulary terms must be UTF-8")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let vocabulary = VocabularyMatcher::new(terms)?;
    let engine = Whisper::load(model)?;
    let transcription = Transcription::streaming(engine)
        .with(RemoveHesitations)
        .with(vocabulary);

    let mut recording = RecordingReader::from_wav_file(audio)?;
    let transcript = transcription.transcribe(&mut recording, &language)?;
    println!("{}", transcript.as_str());
    Ok(())
}
