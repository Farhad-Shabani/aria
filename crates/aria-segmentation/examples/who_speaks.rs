use aria_kit::audio::{CANONICAL_SAMPLE_RATE, RecordingReader};
use aria_kit::segmentation::{Engine, Segmenter};
use aria_segmentation::pyannote::{Config, Pyannote};

const USAGE: &str = "usage: who_speaks MODEL_FILE AUDIO.wav";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args_os().skip(1);
    let model = arguments.next().ok_or(USAGE)?;
    let audio = arguments.next().ok_or(USAGE)?;
    let mut engine = Pyannote::load_from(Config {
        model: model.into(),
    })?;
    let mut recording = RecordingReader::from_wav_file(audio)?;
    recording.fill()?;
    let shape = engine.shape();
    let mut chunk = recording.samples().to_vec();
    chunk.resize(shape.samples, 0.0);
    let frames = engine.segment(&chunk)?;
    let frame_seconds = shape.frame_shift as f64 / f64::from(CANONICAL_SAMPLE_RATE);
    for voice in 0..shape.speakers {
        let spoken = frames
            .iter()
            .filter(|activity| activity.speaks(voice))
            .count();
        let seconds = spoken as f64 * frame_seconds;
        println!("voice {voice}: {seconds:.1} s");
    }
    Ok(())
}
