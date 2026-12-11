use aria_kit::audio::{CANONICAL_SAMPLE_RATE, RecordingReader};
use aria_kit::voice_activity::SileroVad;

const USAGE: &str = "usage: speech_regions AUDIO.wav";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let audio = std::env::args_os().nth(1).ok_or(USAGE)?;
    let mut recording = RecordingReader::from_wav_file(audio)?;
    recording.fill()?;

    let mut vad = SileroVad::load()?;
    let rate = f64::from(CANONICAL_SAMPLE_RATE);
    for region in vad.speech_regions(recording.samples())? {
        let start = region.start as f64 / rate;
        let end = region.end as f64 / rate;
        println!("speech from {start:.2} s to {end:.2} s");
    }
    Ok(())
}
