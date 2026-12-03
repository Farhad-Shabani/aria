//! WAV-replay capture for unattended benchmarking and testing.
//!
//! Replays one fixed recording instead of opening the microphone. `new`
//! validates the file and reads it into memory, so every recording replays
//! the same audio and a bad fixture fails before the first one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::StopSignal;
use crate::audio::limit::{LimitedWriter, maximum_samples};
use crate::audio::recording::{self, Halt};
use crate::audio::wav::{
    WavFileReader, check_declared_length, collect_samples, open_canonical_wav,
};
use crate::audio::{RecordingReader, RecordingSource, canonical_duration, canonical_samples};
use crate::primitives::file_inspection::{InspectedFile, InspectionError};

use super::RecordingMode;
use super::{AudioCapture, CaptureError, Source};

type Result<T> = std::result::Result<T, WavReplayError>;

/// Short enough that a reader is never far behind the fixture's clock.
const PACED_CHUNK: Duration = Duration::from_millis(100);
const CHUNK_SAMPLES: usize = canonical_samples(PACED_CHUNK) as usize;
/// Longer than any reader spends on one chunk, a slow decode included. When
/// no reader of a lockstep replay moves for this long, one of them is stuck.
const STALL: Duration = Duration::from_secs(120);

/// How a WAV replay delivers its samples. `Immediate` writes the whole file
/// before `start` returns. `Realtime` writes it at recorded speed, so
/// transcription overlaps capture as on a real press. `Lockstep` writes it
/// in the same chunks as `Realtime`, but writes each chunk only after every
/// reader has finished with the one before. Readers then see the same audio
/// at the same points however fast the machine runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReplayPace {
    Immediate,
    Realtime,
    Lockstep,
}

#[derive(Debug)]
pub struct WavReplayCapture {
    maximum_duration: Duration,
    pace: ReplayPace,
    samples: Arc<Vec<i16>>,
}

impl WavReplayCapture {
    pub fn new(
        maximum_duration: Duration,
        wav_path: &Path,
        pace: ReplayPace,
    ) -> std::result::Result<Self, CaptureError> {
        let samples = read_replay_samples(wav_path, maximum_duration)?;
        Ok(Self {
            maximum_duration,
            pace,
            samples: Arc::new(samples),
        })
    }
}

impl AudioCapture for WavReplayCapture {
    /// Replays the WAV into a new recording. A `Realtime` or `Lockstep`
    /// replay ends early when `stop` fires. `mode` is ignored: replay runs
    /// no voice-activity detection.
    fn start(
        &self,
        _mode: RecordingMode,
        source: Source,
        stop: StopSignal,
    ) -> std::result::Result<RecordingReader, CaptureError> {
        let Source::Microphone(_inputs) = source else {
            return Err(CaptureError::PushedUnsupported);
        };
        let mut recording = match self.pace {
            ReplayPace::Immediate => RecordingReader::from_pcm16(&self.samples),
            ReplayPace::Realtime => self.spawn(recording::ends(), stop, replay_paced)?,
            ReplayPace::Lockstep => {
                self.spawn(recording::ends_in_lockstep(), stop, replay_in_lockstep)?
            }
        };
        recording.wait_for_capture()?;
        Ok(recording)
    }
}

impl WavReplayCapture {
    /// Writes the samples into `ends` from a thread of its own, at the pace
    /// `replay` keeps.
    fn spawn(
        &self,
        (recording, writer): (RecordingReader, recording::RecordingWriter),
        stop: StopSignal,
        replay: fn(LimitedWriter, &[i16], &StopSignal) -> std::result::Result<(), CaptureError>,
    ) -> std::result::Result<RecordingReader, CaptureError> {
        let limited = LimitedWriter::new(self.maximum_duration, &writer)?;
        let samples = Arc::clone(&self.samples);
        writer.begin(RecordingSource::Prerecorded);
        thread::Builder::new()
            .name("aria-wav-replay".to_owned())
            .spawn(move || {
                let result = replay(limited, &samples, &stop);
                // Drop `stop` before closing the writer, so state it
                // owns is released before a reader sees capture end.
                drop(stop);
                writer.close(result);
            })
            .map_err(WavReplayError::SpawnReplay)?;
        Ok(recording)
    }

    /// Runs the checks `new` runs on a fixture, without reading its samples.
    /// Returns the validated path.
    pub fn check(
        wav_path: &Path,
        maximum_duration: Duration,
    ) -> std::result::Result<PathBuf, CaptureError> {
        checked_reader(wav_path, maximum_duration).map(|(path, _unread)| path)
    }
}

/// Writes the samples to `limited` at recorded speed until they run out or
/// `stop` fires. Each chunk is due at a fixed offset from the start, so one
/// slow write does not delay every later chunk. That offset is where the
/// chunk's audio ends: a microphone cannot hand over a sample before it is
/// spoken.
fn replay_paced(
    mut limited: LimitedWriter,
    samples: &[i16],
    stop: &StopSignal,
) -> std::result::Result<(), CaptureError> {
    let started = Instant::now();
    let mut written = 0;
    for batch in samples.chunks(CHUNK_SAMPLES) {
        written += batch.len() as u64;
        let due = started + canonical_duration(written);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
        limited.push(batch)?;
        if stop.should_stop() {
            break;
        }
    }
    Ok(limited.finish()?)
}

/// Writes the samples to `limited` in the chunks `replay_paced` writes, each
/// once every reader has caught up, until they run out or `stop` fires.
/// When the samples run out, capture ends only after every reader has
/// finished with the last chunk, as when a person stops after speaking.
fn replay_in_lockstep(
    mut limited: LimitedWriter,
    samples: &[i16],
    stop: &StopSignal,
) -> std::result::Result<(), CaptureError> {
    let stopped = || stop.should_stop();
    for batch in samples.chunks(CHUNK_SAMPLES).chain([&[][..]]) {
        match limited.push_when_caught_up(batch, &stopped, STALL)? {
            Ok(()) => {}
            Err(Halt::Stopped) => break,
            Err(Halt::Stalled(after)) => return Err(WavReplayError::Stalled(after).into()),
        }
    }
    Ok(limited.finish()?)
}

#[derive(Debug, thiserror::Error)]
pub enum WavReplayError {
    #[error("the capture WAV file cannot be used")]
    UnusableFile(#[source] InspectionError),

    #[error("failed to start the paced replay thread")]
    SpawnReplay(#[source] std::io::Error),

    #[error("no reader of the lockstep replay moved for {0:?}")]
    Stalled(Duration),
}

/// Rejects fixtures another user could have planted or tampered with — the
/// same trust policy model files get.
fn validate_replay_file(path: &Path) -> Result<PathBuf> {
    InspectedFile::inspect(path.to_path_buf())
        .and_then(InspectedFile::require_regular_file)
        .and_then(InspectedFile::require_trusted)
        .map_err(WavReplayError::UnusableFile)
}

fn read_replay_samples(
    path: &Path,
    maximum_duration: Duration,
) -> std::result::Result<Vec<i16>, CaptureError> {
    let (path, reader) = checked_reader(path, maximum_duration)?;
    Ok(collect_samples(reader, &path)?)
}

/// Validates the fixture and returns the reader the checks ran on. Samples
/// are read from this same reader, so a file swapped in after the length
/// check is never read.
fn checked_reader(
    path: &Path,
    maximum_duration: Duration,
) -> std::result::Result<(PathBuf, WavFileReader), CaptureError> {
    maximum_samples(maximum_duration)?;
    let path = validate_replay_file(path)?;
    let reader = open_canonical_wav(&path)?;
    check_declared_length(&reader, &path, maximum_duration)?;
    Ok((path, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::WavError;
    use crate::audio::capture::{Inputs, PushedFeed};
    use crate::audio::testing::{FIXTURE_SAMPLES, canonical_fixture, write_fixture};
    use crate::audio::wav::wav_spec;

    const MAXIMUM_DURATION: Duration = Duration::from_secs(10);
    const PACE: ReplayPace = ReplayPace::Immediate;

    #[test]
    fn a_refused_feed_never_says_it_finished() {
        let directory = tempfile::tempdir().unwrap();
        let replay = WavReplayCapture::new(
            Duration::from_secs(5),
            &canonical_fixture(directory.path()),
            ReplayPace::Immediate,
        )
        .unwrap();
        let (told, finished) = std::sync::mpsc::channel();
        let feed = PushedFeed::new(
            Vec::new(),
            std::sync::mpsc::channel().1,
            Duration::ZERO,
            move |_end| {
                told.send(()).unwrap();
            },
        );

        let refused = replay.start(
            RecordingMode::UntilStopped,
            Source::Pushed(feed),
            StopSignal::never(),
        );

        assert!(matches!(refused, Err(CaptureError::PushedUnsupported)));
        assert_eq!(finished.try_iter().count(), 0);
    }

    fn started(pace: ReplayPace, stop: StopSignal) -> (tempfile::TempDir, RecordingReader) {
        let directory = tempfile::tempdir().expect("tempdir must be creatable");
        let fixture = canonical_fixture(directory.path());
        let capture =
            WavReplayCapture::new(MAXIMUM_DURATION, &fixture, pace).expect("fixture must load");
        let recording = capture
            .start(
                RecordingMode::UntilStopped,
                Source::Microphone(Inputs::Local),
                stop,
            )
            .expect("replay must start");
        (directory, recording)
    }

    #[test]
    fn replays_the_fixture_as_recorded_audio() {
        let (_directory, mut recording) = started(PACE, StopSignal::never());
        assert_eq!(recording.source(), Some(RecordingSource::Prerecorded));
        recording.fill().expect("the replay already ended");
        assert_eq!(recording.duration(), Duration::from_secs(1));
    }

    /// The point of a paced replay: a reader sees the opening while the rest
    /// is still arriving.
    #[test]
    fn a_paced_replay_arrives_while_the_reader_waits() {
        let (_directory, mut recording) = started(ReplayPace::Realtime, StopSignal::never());

        recording
            .fill_through(CHUNK_SAMPLES as u64)
            .expect("the first chunk arrives");
        let arriving = recording.reached_end();
        recording.fill().expect("the rest arrives");

        assert!(!arriving, "the replay must not be over after one chunk");
        assert_eq!(recording.samples().len(), FIXTURE_SAMPLES);
    }

    #[test]
    fn a_paced_chunk_arrives_once_its_audio_has_been_spoken() {
        let directory = tempfile::tempdir().expect("tempdir must be creatable");
        let fixture = canonical_fixture(directory.path());
        let capture = WavReplayCapture::new(MAXIMUM_DURATION, &fixture, ReplayPace::Realtime)
            .expect("fixture must load");

        let started = Instant::now();
        let mut recording = capture
            .start(
                RecordingMode::UntilStopped,
                Source::Microphone(Inputs::Local),
                StopSignal::never(),
            )
            .expect("replay must start");
        recording.fill_through(1).expect("the first chunk arrives");

        assert!(started.elapsed() >= PACED_CHUNK);
    }

    #[test]
    fn a_lockstep_replay_writes_one_chunk_each_time_its_reader_waits() {
        let (_directory, mut recording) = started(ReplayPace::Lockstep, StopSignal::never());

        std::thread::sleep(PACED_CHUNK);
        let before_any_wait = recording.written();
        recording.fill_through(1).expect("the first chunk arrives");
        let after_one_wait = recording.written();
        recording.fill().expect("the rest arrives");

        assert_eq!(before_any_wait, 0);
        assert_eq!(after_one_wait, CHUNK_SAMPLES as u64);
        assert_eq!(recording.samples().len(), FIXTURE_SAMPLES);
    }

    #[test]
    fn a_lockstep_replay_ends_while_its_reader_waits_for_the_end() {
        let (_directory, recording) = started(ReplayPace::Lockstep, StopSignal::never());

        assert!(recording.wait_for_end(Duration::from_secs(5)));
    }

    #[test]
    fn a_lockstep_replay_writes_the_same_chunks_however_slow_its_readers_are() {
        let trace = |seed: u64| {
            let (_directory, mut recording) = started(ReplayPace::Lockstep, StopSignal::never());
            let mut fork = recording.fork();
            fork.hold_lockstep();
            let read = |reader: &mut RecordingReader, salt: u64| {
                let mut seen = Vec::new();
                for step in 0..FIXTURE_SAMPLES as u64 / CHUNK_SAMPLES as u64 {
                    let pause = (step * 7 + seed * 13 + salt) % 5;
                    std::thread::sleep(Duration::from_millis(pause));
                    reader.fill_through(reader.held_to() + 1).unwrap();
                    seen.push((reader.held_to(), reader.written()));
                }
                seen
            };
            std::thread::scope(|scope| {
                let forked = scope.spawn(|| read(&mut fork, 3));
                (read(&mut recording, 0), forked.join().unwrap())
            })
        };

        let first = trace(1);

        assert_eq!(first, trace(2));
        assert_eq!(first, trace(3));
    }

    #[test]
    fn a_lockstep_replay_ends_when_stopped_while_its_reader_is_at_work() {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (_directory, mut recording) = started(
            ReplayPace::Lockstep,
            StopSignal::from_fn({
                let stop = Arc::clone(&stop);
                move || stop.load(std::sync::atomic::Ordering::Relaxed)
            }),
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = recording.fill();

        assert!(recording.reached_end());
        assert_eq!(recording.written(), 0);
    }

    #[test]
    fn a_lockstep_replay_whose_reader_dropped_writes_on_for_a_fork_kept_for_later() {
        let (_directory, recording) = started(ReplayPace::Lockstep, StopSignal::never());
        let mut kept = recording.fork();
        drop(recording);

        kept.fill().expect("the replay ends");

        assert_eq!(kept.samples().len(), FIXTURE_SAMPLES);
    }

    #[test]
    fn rejects_a_non_canonical_sample_rate() {
        let directory = tempfile::tempdir().expect("tempdir must be creatable");
        let mut spec = wav_spec();
        spec.sample_rate = 44_100;
        let fixture = write_fixture(directory.path(), spec, FIXTURE_SAMPLES);
        let error = WavReplayCapture::new(MAXIMUM_DURATION, &fixture, PACE)
            .expect_err("a 44.1 kHz fixture must be rejected");
        assert!(matches!(
            error,
            CaptureError::Wav(WavError::UnsupportedFormat { .. })
        ));
    }

    #[test]
    fn rejects_a_fixture_writable_by_other_users() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("tempdir must be creatable");
        let fixture = canonical_fixture(directory.path());
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o666))
            .expect("fixture permissions must be settable");
        let error = WavReplayCapture::new(MAXIMUM_DURATION, &fixture, PACE)
            .expect_err("a group/other-writable fixture must be rejected");
        assert!(matches!(
            error,
            CaptureError::WavReplay(WavReplayError::UnusableFile(
                InspectionError::WritableByOthers { .. }
            ))
        ));
    }

    #[test]
    fn rejects_a_relative_path() {
        let error = WavReplayCapture::new(MAXIMUM_DURATION, Path::new("fixture.wav"), PACE)
            .expect_err("a relative path must be rejected");
        assert!(matches!(
            error,
            CaptureError::WavReplay(WavReplayError::UnusableFile(
                InspectionError::NotAbsolute { .. }
            ))
        ));
    }

    #[test]
    fn rejects_a_fixture_longer_than_the_recording_timeout() {
        let directory = tempfile::tempdir().expect("tempdir must be creatable");
        let fixture = write_fixture(directory.path(), wav_spec(), 2 * FIXTURE_SAMPLES);
        let error = WavReplayCapture::new(Duration::from_secs(1), &fixture, PACE)
            .expect_err("an over-long fixture must be rejected");
        assert!(matches!(error, CaptureError::Wav(WavError::TooLong { .. })));
    }
}
