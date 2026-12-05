//! Prototype replay bench: a WAV through a real session at real-time pace.
//! Run with REPLAY_WAV and REPLAY_OUT set:
//! cargo test -p aria-voice --release replay::replay -- --ignored --nocapture

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aria_kit::audio::read_wav;
use aria_kit::cancel::CancelToken;
use aria_settings::event::EventEmitter;

use super::probe::{PROBE, Probe};
use super::sink::TranscriptFile;
use super::tap::SystemAudioCapture;
use super::*;
use crate::config::{SpeakerConfig, SttConfig, SttDevice, SystemTranscriptionConfig, SystemTranscriptionEngine};
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;

const BLOCK: usize = 1_600;
const TAIL: Duration = Duration::from_secs(15);

#[test]
#[ignore = "needs models and a WAV"]
fn replay() {
    let wav = PathBuf::from(std::env::var("REPLAY_WAV").unwrap());
    let out = PathBuf::from(std::env::var("REPLAY_OUT").unwrap());
    std::fs::create_dir_all(&out).unwrap();
    let models = PathBuf::from(std::env::var("HOME").unwrap()).join(".aria/models");
    let clip = read_wav(&wav).unwrap();
    assert_eq!(clip.sample_rate(), 16_000, "convert to 16 kHz mono first");
    let mut samples = clip.samples().to_vec();
    samples.extend(std::iter::repeat_n(0.0, 16 * TAIL.as_millis() as usize));
    let start = Arc::new(Mutex::new(None::<Instant>));
    let started = start.clone();
    let (capture, recording) = SystemAudioCapture::spawn_with(move |mut writer, _| {
        let begun = Instant::now();
        *started.lock().unwrap() = Some(begun);
        for (n, block) in samples.chunks(BLOCK).enumerate() {
            let due = begun + Duration::from_millis(100 * n as u64);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            writer.push(block);
        }
        writer.finish();
        Ok(())
    })
    .unwrap();
    let profiles = tempfile::tempdir().unwrap();
    let speaker = SpeakerConfig {
        model: models.join("wespeaker/en/model.onnx"),
        segmentation_model: models.join("pyannote/segmentation-3.0.onnx"),
        profiles_dir: profiles.path().to_path_buf(),
    };
    let config = SystemTranscriptionConfig {
        engine: SystemTranscriptionEngine::new(SttConfig::Parakeet {
            model_directory: models.join("parakeet/parakeet-tdt-0.6b-v3"),
            device: SttDevice::Cpu,
        })
        .unwrap(),
    };
    let log: Arc<Mutex<Vec<(Instant, SystemTranscriptionEvent)>>> = Arc::default();
    let sink_log = log.clone();
    let events = EventEmitter::forwarded_by(move |event| {
        sink_log.lock().unwrap().push((Instant::now(), event));
    });
    let (sink, path) = TranscriptFile::create(&out).unwrap();
    PROBE.lock().unwrap().clear();
    run_session(
        &config,
        &speaker,
        SpeakerModel::check(&speaker),
        &VocabularyMatcher::default(),
        &events,
        capture,
        recording,
        sink,
        &CancelToken::new(),
    )
    .unwrap();
    let begun = start.lock().unwrap().unwrap();
    let ms = |at: Instant| at.saturating_duration_since(begun).as_millis();
    let mut text = String::new();
    for (at, event) in log.lock().unwrap().iter() {
        writeln!(text, "{}\t{event:?}", ms(*at)).unwrap();
    }
    std::fs::write(out.join("events.txt"), text).unwrap();
    let mut text = String::new();
    for (at, probe) in PROBE.lock().unwrap().iter() {
        let line = match probe {
            Probe::Shown { index, end, label } => format!("shown\t{index}\t{}\t{}", end.map_or(-1, |end| end as i64), label.as_deref().unwrap_or("-")),
            Probe::Set { index, label } => format!("set\t{index}\t\t{}", label.as_deref().unwrap_or("-")),
            Probe::Rebuild { micros } => format!("rebuild\t{micros}"),
        };
        writeln!(text, "{}\t{line}", ms(*at)).unwrap();
    }
    std::fs::write(out.join("probe.tsv"), text).unwrap();
    std::fs::copy(&path, out.join("transcript.txt")).unwrap();
}
