//! How long the voice detector takes per frame, to compare backends and
//! session settings. Run it under `/usr/bin/time -l` for CPU time and peak
//! RSS. It scores enough audio that loading the model adds little to either.

use std::time::{Duration, Instant};

use aria_kit::voice_activity::{SileroVad, VoiceActivityDetector};

const FRAME: usize = <SileroVad as VoiceActivityDetector>::FRAME_SAMPLES;
const SAMPLE_RATE: u32 = 16_000;
/// Scored as one stream, with the file repeated, as a long recording would
/// be.
const AUDIO_SECONDS: u32 = 600;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).ok_or("usage: vad_timing <wav>")?;
    let mut reader = hound::WavReader::open(&path)?;
    let spec = reader.spec();
    // hound widens 8-bit samples to i16 without scaling them, so 8-bit audio
    // would reach the detector far too quiet.
    if spec.sample_rate != SAMPLE_RATE
        || spec.channels != 1
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        return Err("the file must be 16 kHz mono 16-bit PCM".into());
    }
    let samples: Vec<i16> = reader.samples::<i16>().collect::<Result<_, _>>()?;
    let frames: Vec<&[i16]> = samples.chunks_exact(FRAME).collect();
    if frames.is_empty() {
        return Err("the file is shorter than one frame".into());
    }

    let started = Instant::now();
    let mut vad = SileroVad::load()?;
    let load = started.elapsed();

    let count = (AUDIO_SECONDS * SAMPLE_RATE) as usize / FRAME;
    let mut times = Vec::with_capacity(count);
    for frame in frames.iter().cycle().take(count) {
        let started = Instant::now();
        vad.probability(frame)?;
        times.push(started.elapsed());
    }
    let scoring: Duration = times.iter().sum();
    times.sort_unstable();
    let quantile = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    let micros = |time: Duration| time.as_secs_f64() * 1e6;

    println!("load        {:8.1} ms", load.as_secs_f64() * 1e3);
    println!("frames      {count:8} ({AUDIO_SECONDS} s of audio)");
    println!("median      {:8.1} µs", micros(quantile(0.5)));
    println!("p95         {:8.1} µs", micros(quantile(0.95)));
    println!("p99         {:8.1} µs", micros(quantile(0.99)));
    println!(
        "wall/audio  {:8.3} ms per second",
        scoring.as_secs_f64() * 1e3 / f64::from(AUDIO_SECONDS)
    );
    Ok(())
}
