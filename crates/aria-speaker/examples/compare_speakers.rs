use std::path::Path;

use aria_kit::audio::RecordingReader;
use aria_kit::speaker::{ENROLLED_THRESHOLD, Embedder};
use aria_speaker::wespeaker::WeSpeaker;

const USAGE: &str = "usage: compare_speakers MODEL_FILE FIRST.wav SECOND.wav";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args_os().skip(1);
    let model = arguments.next().ok_or(USAGE)?;
    let first = arguments.next().ok_or(USAGE)?;
    let second = arguments.next().ok_or(USAGE)?;

    let mut engine = WeSpeaker::load(Path::new(&model))?;
    let first = embedding(&mut engine, &first)?;
    let second = embedding(&mut engine, &second)?;

    // Embeddings have unit length, so their dot product is their cosine similarity.
    let similarity: f32 = first.iter().zip(&second).map(|(a, b)| a * b).sum();
    let verdict = if similarity >= ENROLLED_THRESHOLD {
        "same"
    } else {
        "different"
    };
    println!("similarity {similarity:.2}: {verdict} speaker");
    Ok(())
}

fn embedding(
    engine: &mut WeSpeaker,
    audio: impl AsRef<Path>,
) -> Result<Vec<f32>, Box<dyn std::error::Error>> {
    let mut recording = RecordingReader::from_wav_file(audio)?;
    recording.fill()?;
    let embedding = engine.embed(recording.samples())?;
    Ok(embedding.ok_or("no voice: under 0.5 s of speech, or too quiet")?)
}
