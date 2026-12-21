//! An input device's stream, and the ring that carries its samples off the
//! real-time callback.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, SupportedStreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::audio::capture::modes::CaptureProgress;
use crate::audio::{InputDeviceId, RecordingWriter, duration_at, samples_at};
use crate::voice_activity::VoiceActivityDetector;

use super::devices::{fallback_device, open_target};
use super::resampling::SampleRateConverter;
use super::worker::{IdleMonitor, IdleObservation};
use super::{MicrophoneError, Result};

/// Rides out a page-in stall on the draining thread.
const SAMPLE_RING_DURATION: Duration = Duration::from_secs(5);
const MAX_INPUT_SAMPLE_RATE: u32 = 384_000;
pub(super) const DRAIN_BUFFER_SAMPLES: usize = 1_024;

/// A microphone stream and the state that decodes it. It opens paused, so
/// the device runs only between `play` and `pause`.
pub(super) struct LiveStream {
    /// A macOS input stream stays on this device when the default moves.
    device: InputDeviceId,
    stream: cpal::Stream,
    pub(super) input: StreamInput,
}

pub(super) struct StreamInput {
    consumer: Consumer<i16>,
    read_to: u64,
    discard_to: u64,
    status: Arc<CaptureStatus>,
    converter: SampleRateConverter,
    errors: Receiver<cpal::Error>,
    health: InputHealth,
}

struct InputHealth {
    rate: u32,
    playing: Option<InputProgress>,
}

struct InputProgress {
    started: Instant,
    first_frame: u64,
    missing: Duration,
    overloads: Option<OverloadBurst>,
}

struct OverloadBurst {
    first: Instant,
    last_frame: u64,
}

impl InputHealth {
    const RECOVERY: Duration = Duration::from_secs(2);

    fn start(&mut self, now: Instant, position: u64) {
        self.playing = Some(InputProgress {
            started: now,
            first_frame: position,
            missing: Duration::ZERO,
            overloads: None,
        });
    }

    fn check(&mut self, now: Instant, boundary: Boundary) -> Result<()> {
        let Some(progress) = &mut self.playing else {
            return Ok(());
        };
        let position = boundary.position();
        let audio = duration_at(position - progress.first_frame, self.rate);
        let elapsed = now.saturating_duration_since(progress.started);
        let missing = (progress.missing + elapsed).saturating_sub(audio);
        if missing >= Self::RECOVERY {
            tracing::warn!(?missing, "microphone fell behind real time");
            return Err(MicrophoneError::StreamEnded.into());
        }
        if audio >= Self::RECOVERY {
            // Device and monotonic clocks drift. A window within 1% of
            // real time clears earlier losses instead of accumulating them.
            progress.missing = if elapsed <= audio + audio / 100 {
                Duration::ZERO
            } else {
                missing
            };
            progress.started = now;
            progress.first_frame = position;
        }

        // Core Audio can report lost speech even at the nominal frame rate.
        if let Some(burst) = &progress.overloads
            && duration_at(position - burst.last_frame, self.rate) >= Self::RECOVERY
        {
            progress.overloads = None;
        }
        if boundary.has_gap() {
            let burst = progress.overloads.get_or_insert(OverloadBurst {
                first: now,
                last_frame: position,
            });
            if now.saturating_duration_since(burst.first) >= Self::RECOVERY {
                tracing::warn!("microphone overloads continued without recovery");
                return Err(MicrophoneError::StreamEnded.into());
            }
            burst.last_frame = position;
        }
        Ok(())
    }
}

/// Checks the fallback microphone as `LiveStream::open` does, without opening
/// a stream, because that triggers the permission prompt. Returns the device
/// name.
pub fn check_fallback_input_device() -> Result<String> {
    let device = fallback_device().ok_or(MicrophoneError::NoInputDevice)?;
    // Not `Display`: it panics if the description fails, which happens when
    // the device was unplugged after it was chosen.
    let description = device
        .description()
        .map_err(|source| MicrophoneError::DeviceDescription(Box::new(source)))?;
    select_input_config(&device)?;
    Ok(description.name().to_owned())
}

impl LiveStream {
    /// Opens the device `wanted` names while it's available, else the
    /// fallback.
    pub(super) fn open(wanted: Option<&InputDeviceId>) -> Result<Self> {
        let (device, id) = open_target(wanted)?;
        let config = select_input_config(&device)?;
        let (producer, errors, input) = sample_ring(config.sample_rate(), config.channels())?;
        let stream = build_stream(&device, config, producer, errors)?;
        Ok(Self {
            device: id,
            stream,
            input,
        })
    }

    pub(super) fn device(&self) -> &InputDeviceId {
        &self.device
    }

    pub(super) fn play(&mut self) -> Result<()> {
        if self.input.health.playing.is_some() {
            return Ok(());
        }
        let position = self.input.status.current().position();
        self.stream
            .play()
            .map_err(|source| MicrophoneError::StartStream(Box::new(source)))?;
        self.input.health.start(Instant::now(), position);
        Ok(())
    }

    /// Stops the device and drops the audio it buffered, so the next `play`
    /// starts with nothing from before the pause.
    pub(super) fn pause(&mut self) -> Result<()> {
        if self.input.health.playing.is_none() {
            return Ok(());
        }
        self.stream
            .pause()
            .map_err(|source| MicrophoneError::PauseStream(Box::new(source)))?;
        self.input.health.playing = None;
        self.input.discard_buffered();
        Ok(())
    }
}

impl StreamInput {
    pub(super) fn discard_idle_gap<V: VoiceActivityDetector, I: IdleMonitor>(
        &mut self,
        pre_press: &mut VecDeque<i16>,
        vad: &mut V,
        monitor: &mut I,
    ) {
        if self.status.snapshot().has_gap() {
            let at = self.status.idle_cut.load(Ordering::Acquire);
            self.discard_to = self.discard_to.max(at);
            self.discard_partial();
            pre_press.clear();
            vad.reset();
            monitor.reset();
        }
    }

    fn discard_buffered(&mut self) {
        self.discard_to = self.status.submitted_to.load(Ordering::Acquire);
        self.skip_discarded(self.status.current().available_from(self.read_to));
        self.discard_partial();
    }

    fn skip_discarded(&mut self, available: usize) -> usize {
        let count = self
            .discard_to
            .saturating_sub(self.read_to)
            .min(available as u64);
        if count > 0 {
            self.consumer
                .read_chunk(count as usize)
                .expect("only this consumer removes samples from the ring")
                .commit_all();
            self.read_to += count;
        }
        count as usize
    }

    pub(super) fn snapshot(&mut self, writer: &RecordingWriter) -> (Result<()>, BufferedAudio<'_>) {
        let boundary = self.status.snapshot();
        let state = self.state_at(boundary, Instant::now());
        let remaining = boundary.available_from(self.read_to);
        if boundary.has_gap() {
            writer.mark_audio_gap();
        }
        let buffered = BufferedAudio {
            input: self,
            remaining,
        };
        (state, buffered)
    }

    pub(super) fn discard_partial(&mut self) {
        self.converter.reset();
    }

    fn pop_buffered<'samples>(
        &mut self,
        remaining: &mut usize,
        destination: &'samples mut [i16],
    ) -> Result<&'samples mut [i16]> {
        *remaining -= self.skip_discarded(*remaining);
        let before = *remaining;
        let samples = self
            .converter
            .pop(&mut self.consumer, remaining, destination)?;
        self.read_to += (before - *remaining) as u64;
        Ok(samples)
    }

    pub(super) fn check_state(&mut self) -> Result<()> {
        self.state_at(self.status.current(), Instant::now())
    }

    fn state_at(&mut self, boundary: Boundary, now: Instant) -> Result<()> {
        boundary.check(&self.errors)?;
        self.health.check(now, boundary)
    }

    /// Moves pending samples into the bounded pre-press buffer, keeping its
    /// newest `capacity` samples.
    pub(super) fn drain_into<V: VoiceActivityDetector, I: IdleMonitor>(
        &mut self,
        pre_press: &mut VecDeque<i16>,
        capacity: usize,
        vad: &mut V,
        monitor: &mut I,
    ) -> Result<()> {
        let mut remaining = self.status.current().available_from(self.read_to);
        let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
        loop {
            self.discard_idle_gap(pre_press, vad, monitor);
            let samples = self.pop_buffered(&mut remaining, &mut scratch)?;
            self.check_state()?;
            if samples.is_empty() {
                return Ok(());
            }
            let kept = match monitor.observe(vad, samples) {
                IdleObservation::Continue => &samples[..],
                // The wake word stays out of the recording; the command that
                // follows it in the same chunk does not.
                IdleObservation::Detected { command_start } => {
                    pre_press.clear();
                    &samples[command_start..]
                }
            };
            pre_press.extend(kept.iter().copied());
            if pre_press.len() > capacity {
                pre_press.drain(..pre_press.len() - capacity);
            }
        }
    }
}

pub(super) struct BufferedAudio<'a> {
    input: &'a mut StreamInput,
    remaining: usize,
}

impl BufferedAudio<'_> {
    pub(super) fn pop<'samples>(
        &mut self,
        destination: &'samples mut [i16],
    ) -> Result<&'samples mut [i16]> {
        self.input.pop_buffered(&mut self.remaining, destination)
    }

    fn drain(
        &mut self,
        mut append: impl FnMut(&[i16]) -> Result<CaptureProgress>,
    ) -> Result<CaptureProgress> {
        let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
        while let samples @ [_, ..] = self.pop(&mut scratch)? {
            if append(samples)? == CaptureProgress::Complete {
                return Ok(CaptureProgress::Complete);
            }
        }
        Ok(CaptureProgress::Continue)
    }

    pub(super) fn finish(
        mut self,
        mut append: impl FnMut(&[i16]) -> Result<CaptureProgress>,
    ) -> Result<()> {
        if self.drain(&mut append)? == CaptureProgress::Continue {
            self.input.converter.finish()?;
            self.drain(append)?;
        }
        Ok(())
    }
}

struct CaptureProducer {
    samples: Producer<i16>,
    channels: u16,
    status: Arc<CaptureStatus>,
}

impl CaptureProducer {
    fn push<T>(&mut self, input: &[T])
    where
        T: Sample,
        i16: FromSample<T>,
    {
        let frames = input.chunks_exact(usize::from(self.channels));
        if !frames.remainder().is_empty() {
            self.status.notify(INCOMPLETE_FRAME);
            return;
        }

        let frame_count = frames.len();
        let Ok(chunk) = self.samples.write_chunk_uninit(frame_count) else {
            self.status.notify(OVERRUN);
            return;
        };
        self.status.begin(frame_count);
        chunk.fill_from_iter(frames.map(|frame| downmix(frame, self.channels)));
        self.status.publish(frame_count);
    }
}

impl Drop for CaptureProducer {
    fn drop(&mut self) {
        self.status.notify(ENDED);
    }
}

// Keep the write position and flags in one atomic so a stop can't
// see resumed samples without their gap.
const GAP: u64 = 1 << 63;
const INCOMPLETE_FRAME: u64 = 1 << 62;
const OVERRUN: u64 = 1 << 61;
const STREAM_ERROR: u64 = 1 << 60;
const ENDED: u64 = 1 << 59;
const POSITION: u64 = !(GAP | INCOMPLETE_FRAME | OVERRUN | STREAM_ERROR | ENDED);

#[derive(Clone, Copy)]
struct Boundary(u64);

impl Boundary {
    fn position(self) -> u64 {
        self.0 & POSITION
    }

    fn available_from(self, read_to: u64) -> usize {
        (self.position() - read_to) as usize
    }

    fn has_gap(self) -> bool {
        self.0 & GAP != 0
    }

    fn check(self, errors: &Receiver<cpal::Error>) -> Result<()> {
        if self.0 & INCOMPLETE_FRAME != 0 {
            return Err(MicrophoneError::IncompleteFrame.into());
        }
        if self.0 & OVERRUN != 0 {
            return Err(MicrophoneError::Overrun.into());
        }
        if self.0 & STREAM_ERROR != 0
            && let Ok(error) = errors.try_recv()
        {
            return Err(MicrophoneError::Stream(Box::new(error)).into());
        }
        if self.0 & ENDED != 0 {
            return Err(MicrophoneError::StreamEnded.into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct CaptureStatus {
    boundary: AtomicU64,
    submitted_to: AtomicU64,
    idle_cut: AtomicU64,
}

impl CaptureStatus {
    // An idle gap must discard even the frames still being downmixed.
    fn begin(&self, frames: usize) {
        let at = self.submitted_to.load(Ordering::Relaxed);
        self.submitted_to
            .store(at + frames as u64, Ordering::Release);
    }

    fn publish(&self, frames: usize) {
        self.boundary.fetch_add(frames as u64, Ordering::Release);
    }

    fn notify(&self, flag: u64) {
        self.boundary.fetch_or(flag, Ordering::Release);
    }

    fn gap(&self) {
        let at = self.submitted_to.load(Ordering::Acquire);
        self.idle_cut.store(at, Ordering::Release);
        self.notify(GAP);
    }

    fn current(&self) -> Boundary {
        Boundary(self.boundary.load(Ordering::Acquire))
    }

    fn snapshot(&self) -> Boundary {
        let boundary = self.current();
        if boundary.has_gap() {
            Boundary(self.boundary.fetch_and(!GAP, Ordering::Acquire))
        } else {
            boundary
        }
    }
}

struct StreamErrors {
    status: Arc<CaptureStatus>,
    failures: SyncSender<cpal::Error>,
}

impl StreamErrors {
    fn report(&self, error: cpal::Error) {
        // Core Audio keeps running after an overload. Leave room for a fatal error.
        if cfg!(target_os = "macos") && error.kind() == cpal::ErrorKind::Xrun {
            self.status.gap();
        } else if self.failures.try_send(error).is_ok() {
            self.status.notify(STREAM_ERROR);
        }
    }
}

fn sample_ring(
    sample_rate: u32,
    channels: u16,
) -> Result<(CaptureProducer, StreamErrors, StreamInput)> {
    let capacity = duration_sample_count(SAMPLE_RING_DURATION, sample_rate)?;
    let (producer, consumer) = RingBuffer::new(capacity);
    let status = Arc::new(CaptureStatus::default());
    let (failures, errors) = sync_channel(1);

    Ok((
        CaptureProducer {
            samples: producer,
            channels,
            status: Arc::clone(&status),
        },
        StreamErrors {
            status: Arc::clone(&status),
            failures,
        },
        StreamInput {
            consumer,
            read_to: 0,
            discard_to: 0,
            status,
            converter: SampleRateConverter::new(sample_rate)?,
            errors,
            health: InputHealth {
                rate: sample_rate,
                playing: None,
            },
        },
    ))
}

fn select_input_config(device: &cpal::Device) -> Result<SupportedStreamConfig> {
    let config = device
        .default_input_config()
        .map_err(|source| MicrophoneError::DefaultConfiguration(Box::new(source)))?;
    if config.channels() == 0 {
        return Err(MicrophoneError::NoInputChannels.into());
    }
    let sample_rate = config.sample_rate();
    if sample_rate == 0 {
        return Err(MicrophoneError::ZeroInputSampleRate.into());
    }
    if sample_rate > MAX_INPUT_SAMPLE_RATE {
        return Err(MicrophoneError::InputSampleRateTooHigh {
            actual: sample_rate,
            maximum: MAX_INPUT_SAMPLE_RATE,
        }
        .into());
    }
    if !supported_sample_format(config.sample_format()) {
        return Err(
            MicrophoneError::UnsupportedSampleFormat(config.sample_format().to_string()).into(),
        );
    }
    tracing::debug!(
        sample_rate,
        channels = config.channels(),
        sample_format = ?config.sample_format(),
        "selected native microphone configuration"
    );
    Ok(config)
}

fn duration_sample_count(duration: Duration, sample_rate: u32) -> Result<usize> {
    usize::try_from(samples_at(duration, sample_rate))
        .map_err(|_error| MicrophoneError::SampleCountOverflow.into())
}

fn supported_sample_format(format: SampleFormat) -> bool {
    matches!(
        format,
        SampleFormat::I16 | SampleFormat::F32 | SampleFormat::U16
    )
}

fn build_stream(
    device: &cpal::Device,
    config: SupportedStreamConfig,
    producer: CaptureProducer,
    errors: StreamErrors,
) -> Result<cpal::Stream> {
    match config.sample_format() {
        SampleFormat::I16 => build_typed_stream::<i16>(device, config, producer, errors),
        SampleFormat::F32 => build_typed_stream::<f32>(device, config, producer, errors),
        SampleFormat::U16 => build_typed_stream::<u16>(device, config, producer, errors),
        format => Err(MicrophoneError::UnsupportedSampleFormat(format.to_string()).into()),
    }
}

fn build_typed_stream<T>(
    device: &cpal::Device,
    config: SupportedStreamConfig,
    mut producer: CaptureProducer,
    errors: StreamErrors,
) -> Result<cpal::Stream>
where
    T: Sample + SizedSample,
    i16: FromSample<T>,
{
    const INITIALIZATION_TIMEOUT: Duration = Duration::from_secs(2);

    device
        .build_input_stream(
            config.config(),
            move |input: &[T], _info| producer.push(input),
            move |error| errors.report(error),
            Some(INITIALIZATION_TIMEOUT),
        )
        .map_err(|source| MicrophoneError::BuildStream(Box::new(source)).into())
}

fn downmix<T>(frame: &[T], channels: u16) -> i16
where
    T: Sample,
    i16: FromSample<T>,
{
    let sum = frame
        .iter()
        .map(|&sample| i64::from(i16::from_sample(sample)))
        .sum::<i64>();
    let average = sum / i64::from(channels);
    match i16::try_from(average) {
        Ok(sample) => sample,
        Err(_error) if average.is_negative() => i16::MIN,
        Err(_error) => i16::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::RecordingMode::UntilStopped;
    use crate::audio::capture::microphone::transfer::capture;
    use crate::audio::capture::microphone::worker::{Disabled, RecordCommand};
    use crate::audio::recording::ends;
    use crate::audio::testing::Loudness;
    use crate::audio::{
        CANONICAL_SAMPLE_RATE, CaptureError, RecordingMode, RecordingReader, SilenceDuration,
        StopSignal,
    };

    fn mono_stream(rate: u32) -> (CaptureProducer, StreamErrors, StreamInput) {
        sample_ring(rate, 1).unwrap()
    }

    fn record(input: &mut StreamInput, mode: RecordingMode, stop: StopSignal) -> RecordingReader {
        let (reader, writer) = ends();
        let request = RecordCommand { mode, writer, stop };
        let result = capture(
            input,
            &request,
            Loudness,
            &mut VecDeque::new(),
            Duration::from_secs(10),
        );
        request.writer.close(result);
        reader
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn audio_resumes_after_an_overload_even_when_stop_arrives_at_the_same_time() {
        use std::cell::{Cell, RefCell};

        use crate::audio::RecordingIssue;

        for stop_on_overload in [false, true] {
            let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
            producer.push(&[16_384_i16]);
            let producer = RefCell::new(producer);
            let resumed = Cell::new(false);
            let stop = StopSignal::from_fn(move || {
                if resumed.replace(true) {
                    return true;
                }
                errors.report(cpal::ErrorKind::Xrun.into());
                producer.borrow_mut().push(&[-16_384_i16]);
                stop_on_overload
            });

            let mut reader = record(&mut input, UntilStopped, stop);
            reader.fill().unwrap();
            assert_eq!(reader.samples(), [0.5, -0.5]);
            assert_eq!(reader.issue(), Some(RecordingIssue::Gap));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_idle_overload_keeps_only_post_gap_audio_without_marking_the_next_recording() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let mut pre_press = VecDeque::from([100_i16]);
        producer.push(&[200_i16]);
        errors.report(cpal::ErrorKind::Xrun.into());
        producer.push(&[16_384_i16]);
        input.discard_idle_gap(&mut pre_press, &mut Loudness, &mut Disabled);
        assert!(pre_press.is_empty());
        let mut reader = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
        reader.fill().unwrap();
        assert_eq!(reader.samples(), [0.5]);
        assert_eq!(reader.issue(), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_idle_overload_discards_partial_conversion_and_keeps_new_native_audio() {
        let (mut producer, errors, mut input) = mono_stream(48_000);
        let mut pre_press = VecDeque::new();
        producer.push(&[16_384_i16; 480]);
        input
            .drain_into(&mut pre_press, 160, &mut Loudness, &mut Disabled)
            .unwrap();
        producer.push(&[16_384_i16; 480]);
        errors.report(cpal::ErrorKind::Xrun.into());
        producer.push(&[0_i16; 480]);
        input
            .drain_into(&mut pre_press, 160, &mut Loudness, &mut Disabled)
            .unwrap();
        errors.report(cpal::ErrorKind::DeviceNotAvailable.into());
        let mut reader = record(&mut input, UntilStopped, StopSignal::never());
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::Stream(_)))
        ));
        assert!(pre_press.is_empty());
        assert_eq!(reader.samples(), [0.0; 160]);
        assert_eq!(
            reader.issue(),
            Some(crate::audio::RecordingIssue::Truncated)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_overload_during_idle_detection_forgets_speech_before_the_gap() {
        use std::convert::Infallible;

        use crate::audio::capture::microphone::wake_word::WakeMonitor;
        use crate::wake_word::{WakeWordDetector, WakeWordMatch};

        struct OverloadedDetector {
            errors: StreamErrors,
            producer: CaptureProducer,
            interrupted: bool,
        }

        impl WakeWordDetector for OverloadedDetector {
            type Error = Infallible;

            fn detect(&mut self, frame: &[i16]) -> std::result::Result<WakeWordMatch, Self::Error> {
                if frame.iter().all(|&sample| sample == 0) {
                    return Ok(WakeWordMatch::Detected);
                }
                if !self.interrupted {
                    self.interrupted = true;
                    self.errors.report(cpal::ErrorKind::Xrun.into());
                    self.producer.push(&[0_i16; Loudness::FRAME_SAMPLES]);
                }
                Ok(WakeWordMatch::NoMatch)
            }

            fn reset(&mut self) {
                self.interrupted = false;
            }
        }

        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(&[1_i16; DRAIN_BUFFER_SAMPLES * 2]);
        let detector = OverloadedDetector {
            errors,
            producer,
            interrupted: false,
        };
        let (events, detections) = sync_channel(1);
        let mut monitor = WakeMonitor::new(detector, events, Loudness::FRAME_SAMPLES);
        let mut pre_press = VecDeque::new();
        input
            .drain_into(&mut pre_press, 2_048, &mut Loudness, &mut monitor)
            .unwrap();
        assert!(pre_press.is_empty());
        input
            .drain_into(&mut pre_press, 2_048, &mut Loudness, &mut monitor)
            .unwrap();
        assert_eq!(pre_press, [0; Loudness::FRAME_SAMPLES]);
        assert!(detections.try_recv().is_err());
    }

    #[test]
    fn device_loss_fails_capture_without_discarding_the_audio_already_received() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(&[16_384_i16; DRAIN_BUFFER_SAMPLES + 1]);
        #[cfg(target_os = "macos")]
        errors.report(cpal::ErrorKind::Xrun.into());
        errors.report(cpal::ErrorKind::DeviceNotAvailable.into());
        let mut reader = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
        let Err(CaptureError::Microphone(MicrophoneError::Stream(cause))) = reader.fill() else {
            panic!("device loss must fail the recording");
        };
        assert_eq!(
            cause.downcast_ref::<cpal::Error>().unwrap().kind(),
            cpal::ErrorKind::DeviceNotAvailable
        );
        assert_eq!(reader.samples(), [0.5; DRAIN_BUFFER_SAMPLES + 1]);
    }

    #[test]
    fn device_loss_keeps_buffered_speech_up_to_the_first_silence_endpoint() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(&[16_384_i16; 2_080]);
        producer.push(&[0_i16; 1_600]);
        producer.push(&[-16_384_i16; 2_080]);
        errors.report(cpal::ErrorKind::DeviceNotAvailable.into());
        let mode = RecordingMode::StopOnSilence {
            trailing_silence: SilenceDuration::new(Duration::from_millis(100)).unwrap(),
        };
        let mut reader = record(&mut input, mode, StopSignal::never());
        let Err(CaptureError::Microphone(MicrophoneError::Stream(cause))) = reader.fill() else {
            panic!("the endpoint must not hide device loss");
        };
        assert_eq!(
            cause.downcast_ref::<cpal::Error>().unwrap().kind(),
            cpal::ErrorKind::DeviceNotAvailable
        );
        assert_eq!(&reader.samples()[..2_080], &[0.5; 2_080]);
        assert_eq!(&reader.samples()[2_080..], &[0.0; 1_600]);
    }

    #[test]
    fn device_loss_flushes_the_last_partial_native_block() {
        let (mut producer, errors, mut input) = mono_stream(48_000);
        producer.push(&[16_384_i16; 480]);
        errors.report(cpal::ErrorKind::DeviceNotAvailable.into());
        let mut reader = record(&mut input, UntilStopped, StopSignal::never());
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::Stream(_)))
        ));
        assert_eq!(reader.samples().len(), 160);
        assert!(reader.samples()[80] > 0.49);
    }

    #[test]
    fn a_normal_stop_keeps_the_last_native_samples_without_leaking_into_the_next_press() {
        for rate in [44_100, 48_000] {
            let (mut producer, _errors, mut input) = mono_stream(rate);
            let frames = rate as usize / 100;
            for blocks in [1, 11] {
                producer.push(&vec![16_384_i16; frames * blocks]);
                let mut first = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
                first.fill().unwrap();
                assert_eq!(first.samples().len(), 160 * blocks);
                assert!(first.samples()[160 * blocks - 80] > 0.49);
                assert_eq!(first.issue(), None);

                producer.push(&vec![0_i16; frames]);
                let mut next = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
                next.fill().unwrap();
                assert_eq!(next.samples(), [0.0; 160]);
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_stop_cannot_take_an_in_flight_callback_without_its_overload() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(&[16_384_i16]);
        // Pause the callback between committing the ring write and publishing it.
        producer.status.begin(1);
        producer.samples.push(-16_384).unwrap();
        let mut first = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
        first.fill().unwrap();
        assert_eq!(first.samples(), [0.5]);
        assert_eq!(first.issue(), None);

        errors.report(cpal::ErrorKind::Xrun.into());
        producer.status.publish(1);
        let mut second = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
        second.fill().unwrap();
        assert_eq!(second.samples(), [-0.5]);
        assert_eq!(second.issue(), Some(crate::audio::RecordingIssue::Gap));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn an_overload_outside_core_audio_remains_a_capture_error() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(&[16_384_i16]);
        errors.report(cpal::ErrorKind::Xrun.into());
        let mut reader = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::Stream(_)))
        ));
        assert_eq!(reader.samples(), [0.5]);
        assert_eq!(
            reader.issue(),
            Some(crate::audio::RecordingIssue::Truncated)
        );
    }

    #[test]
    fn a_stop_does_not_hide_a_producer_that_disappeared_during_capture() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(&[1_i16]);
        let producer = std::cell::Cell::new(Some(producer));
        let stop = StopSignal::from_fn(move || {
            drop(producer.take());
            true
        });
        let mut reader = record(&mut input, UntilStopped, stop);
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
    }

    #[test]
    fn the_final_drain_leaves_new_audio_and_failures_for_the_held_stream() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(&[1_i16; DRAIN_BUFFER_SAMPLES + 1]);
        let (mut reader, writer) = ends();
        let (state, mut buffered) = input.snapshot(&writer);
        let mut drained = 0;
        buffered
            .drain(|samples| {
                if drained == 0 {
                    #[cfg(target_os = "macos")]
                    errors.report(cpal::ErrorKind::Xrun.into());
                    producer.push(&[2_i16]);
                    errors.report(cpal::ErrorKind::DeviceNotAvailable.into());
                }
                writer.push_pcm16(samples);
                drained += samples.len();
                Ok(CaptureProgress::Continue)
            })
            .unwrap();
        writer.close(state);
        reader.fill().unwrap();
        assert_eq!(reader.issue(), None);
        assert_eq!(drained, DRAIN_BUFFER_SAMPLES + 1);
        assert!(matches!(
            input.check_state(),
            Err(CaptureError::Microphone(MicrophoneError::Stream(_)))
        ));
        let mut pre_press = VecDeque::from([1_i16]);
        input
            .drain_into(&mut pre_press, 2, &mut Loudness, &mut Disabled)
            .unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(pre_press, [2]);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(pre_press, [1, 2]);
    }

    #[test]
    fn trickling_silence_cannot_keep_a_failing_recording_alive() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let start = Instant::now();
        input.health.start(start, 0);
        for second in 1..=2 {
            producer.push(&[0_i16; 16]);
            input
                .state_at(input.status.current(), start + Duration::from_secs(second))
                .unwrap();
        }
        let now = start + Duration::from_millis(2_002);
        assert!(matches!(
            input.state_at(input.status.current(), now),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
    }

    #[test]
    fn a_late_packet_cannot_hide_a_stall_on_stop() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        input
            .health
            .start(Instant::now() - Duration::from_secs(3), 0);
        producer.push(&[16_384_i16; 16]);
        let mut reader = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
        assert_eq!(reader.samples(), [0.5; 16]);
        assert_eq!(
            reader.issue(),
            Some(crate::audio::RecordingIssue::Truncated)
        );
    }

    #[test]
    fn only_a_healthy_window_clears_prior_audio_loss() {
        let start = Instant::now();
        for (second_window, should_recover) in [(2, true), (3, false)] {
            let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
            input.health.start(start, 0);
            let frames = [0_i16; 2 * CANONICAL_SAMPLE_RATE as usize];
            producer.push(&frames);
            let first = start + Duration::from_secs(3);
            input.state_at(input.status.current(), first).unwrap();
            producer.push(&frames);
            let second = first + Duration::from_secs(second_window);
            let result = input.state_at(input.status.current(), second);
            if should_recover {
                result.unwrap();
                input
                    .state_at(
                        input.status.current(),
                        second + Duration::from_millis(1_500),
                    )
                    .unwrap();
            } else {
                assert!(matches!(
                    result,
                    Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
                ));
            }
        }
    }

    #[test]
    fn buffered_silence_covers_a_delayed_worker_but_cannot_be_counted_twice() {
        let (mut producer, _errors, mut input) = mono_stream(48_000);
        let start = Instant::now();
        input.health.start(start, 0);
        producer.push(&[0_i16; 48_000 * 3]);
        let late = start + Duration::from_secs(3);
        input.state_at(input.status.current(), late).unwrap();
        let mut pre_press = VecDeque::new();
        input
            .drain_into(&mut pre_press, 16, &mut Loudness, &mut Disabled)
            .unwrap();
        assert_eq!(pre_press, [0; 16]);
        assert!(matches!(
            input.state_at(input.status.current(), late + Duration::from_secs(2)),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
    }

    #[test]
    fn recurring_overloads_fail_even_if_the_device_keeps_sending_frames() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let start = Instant::now();
        input.health.start(start, 0);
        for second in 0..=2 {
            if second > 0 {
                producer.push(&[0_i16; CANONICAL_SAMPLE_RATE as usize]);
            }
            input.status.gap();
            let state =
                input.state_at(input.status.snapshot(), start + Duration::from_secs(second));
            if second < 2 {
                state.unwrap();
            } else {
                assert!(matches!(
                    state,
                    Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
                ));
            }
        }
    }

    #[test]
    fn a_fresh_overload_after_recovery_gets_its_own_window() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let start = Instant::now();
        input.health.start(start, 0);
        input.status.gap();
        input.state_at(input.status.snapshot(), start).unwrap();
        producer.push(&[0_i16; 2 * CANONICAL_SAMPLE_RATE as usize]);
        input.status.gap();
        input
            .state_at(input.status.snapshot(), start + Duration::from_secs(3))
            .unwrap();
    }

    #[test]
    fn a_stall_fails_an_active_or_idle_stream_even_on_stop() {
        let (_producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        input
            .health
            .start(Instant::now() - InputHealth::RECOVERY, 0);
        let mut reader = record(&mut input, UntilStopped, StopSignal::from_fn(|| true));
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
        assert!(matches!(
            input.drain_into(&mut VecDeque::new(), 16, &mut Loudness, &mut Disabled),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
    }

    #[test]
    fn native_input_counts_before_the_resampler_outputs_audio() {
        let (mut producer, _errors, mut input) = mono_stream(48_000);
        let start = Instant::now();
        input.health.start(start, 0);
        producer.push(&[0_i16; 48]);
        let mut pre_press = VecDeque::new();
        input
            .drain_into(&mut pre_press, 16, &mut Loudness, &mut Disabled)
            .unwrap();
        assert!(pre_press.is_empty());
        input
            .state_at(input.status.current(), start + InputHealth::RECOVERY)
            .unwrap();
    }

    #[test]
    fn downmix_averages_the_channels() {
        assert_eq!(downmix(&[1_000_i16, 3_000], 2), 2_000);
        assert_eq!(downmix(&[-400_i16, 0, 400, -800], 4), -200);
    }
}
