//! An input device's stream, and the ring that carries its samples off the
//! real-time callback.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{
    FromSample, InputCallbackInfo, Sample, SampleFormat, SizedSample, StreamInstant,
    SupportedStreamConfig,
};
use rtrb::{Producer, RingBuffer};

use crate::audio::{CANONICAL_SAMPLE_RATE, InputDeviceId, duration_at, samples_at};

use super::devices::{fallback_device, open_target};
use super::heard::{HeardAt, HeardRing};
use super::pre_press::PrePress;
use super::resampling::SampleRateConverter;
use super::worker::IdleObservation;
use super::{MicrophoneError, Result};

/// Rides out a page-in stall on the draining thread.
const SAMPLE_RING_DURATION: Duration = Duration::from_secs(5);
const MAX_INPUT_SAMPLE_RATE: u32 = 384_000;
pub(super) const DRAIN_BUFFER_SAMPLES: usize = 1_024;
/// About the smallest buffer a device offers. With no smaller callbacks, the
/// ring of blocks fills no sooner than the ring of samples.
const MIN_CALLBACK_FRAMES: usize = 15;
const STREAM_INITIALIZATION_TIMEOUT: Duration = Duration::from_secs(2);

/// A microphone stream and the state that decodes it. It opens paused, so
/// the device runs only between `play` and `pause`.
pub(super) struct LiveStream {
    /// A macOS input stream stays on this device when the default moves.
    device: InputDeviceId,
    stream: cpal::Stream,
    pub(super) input: StreamInput,
}

#[derive(Clone, Copy)]
pub(super) enum OutputRate {
    Canonical,
    Native,
}

pub(super) struct StreamInput {
    ring: HeardRing,
    status: Arc<CaptureStatus>,
    converter: SampleRateConverter,
    /// What `converter` puts out.
    rate: u32,
    earliest: Duration,
    errors: Receiver<cpal::Error>,
    health: InputHealth,
}

struct InputHealth {
    rate: u32,
    playing: Option<InputProgress>,
}

enum InputProgress {
    Starting {
        frame: u64,
    },
    Delivering {
        started: Instant,
        first_frame: u64,
        missing: Duration,
    },
}

impl InputHealth {
    const RECOVERY: Duration = Duration::from_secs(2);

    fn start(&mut self, frame: u64) {
        self.playing = Some(InputProgress::Starting { frame });
    }

    fn check(&mut self, now: Instant, frame: u64) -> Result<()> {
        let Some(progress) = &mut self.playing else {
            return Ok(());
        };
        let (started, first_frame, carried) = match &mut *progress {
            InputProgress::Delivering {
                started,
                first_frame,
                missing,
            } => (started, first_frame, missing),
            // A device can take seconds to deliver its first audio.
            InputProgress::Starting { frame: before } if *before == frame => return Ok(()),
            InputProgress::Starting { .. } => {
                *progress = InputProgress::Delivering {
                    started: now,
                    first_frame: frame,
                    missing: Duration::ZERO,
                };
                return Ok(());
            }
        };
        let audio = duration_at(frame - *first_frame, self.rate);
        let elapsed = now.saturating_duration_since(*started);
        let missing = (*carried + elapsed).saturating_sub(audio);
        if missing >= Self::RECOVERY {
            tracing::warn!(?missing, "microphone fell behind real time");
            return Err(MicrophoneError::StreamEnded.into());
        }
        if audio >= Self::RECOVERY {
            // Device and monotonic clocks drift. A window within 1% of
            // real time clears earlier losses instead of accumulating them.
            *carried = if elapsed <= audio + audio / 100 {
                Duration::ZERO
            } else {
                missing
            };
            *started = now;
            *first_frame = frame;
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
    pub(super) fn open(wanted: Option<&InputDeviceId>, rate: OutputRate) -> Result<Self> {
        let (device, id) = open_target(wanted)?;
        let config = select_input_config(&device)?;
        let (producer, errors, input) = sample_ring(config.sample_rate(), config.channels(), rate)?;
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

    /// When `moment` was, on the clock of [`HeardAt`]. It errs late.
    pub(super) fn heard_time(&self, moment: Instant) -> Duration {
        let elapsed = moment.elapsed();
        since_clock_start(self.stream.now()).saturating_sub(elapsed)
    }

    pub(super) fn play(&mut self) -> Result<()> {
        if self.input.health.playing.is_some() {
            return Ok(());
        }
        let frame = self.input.status.frames.load(Ordering::Acquire);
        self.stream
            .play()
            .map_err(|source| MicrophoneError::StartStream(Box::new(source)))?;
        self.input.health.start(frame);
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
    fn discard_buffered(&mut self) {
        self.ring.clear();
        self.converter.reset();
    }

    pub(super) fn rate(&self) -> u32 {
        self.rate
    }

    /// Fills the start of `destination` with the next samples, all from one
    /// callback.
    pub(super) fn pop(&mut self, destination: &mut [i16]) -> Result<Option<HeardAt>> {
        while let Some(heard) = self.converter.pop(&mut self.ring, destination)? {
            let early = heard.samples_before(self.earliest, self.rate);
            if early == 0 {
                return Ok(Some(heard));
            }
            if early < heard.samples {
                destination.copy_within(early..heard.samples, 0);
                return Ok(Some(heard.skip(early, self.rate)));
            }
        }
        Ok(None)
    }

    pub(super) fn skip_before(&mut self, earliest: Duration) {
        self.earliest = earliest;
    }

    pub(super) fn take_gap(&self) -> bool {
        self.status.gap.swap(false, Ordering::AcqRel)
    }

    pub(super) fn check_state(&mut self) -> Result<()> {
        self.state_at(Instant::now())
    }

    fn state_at(&mut self, now: Instant) -> Result<()> {
        self.check_failures()?;
        if self.ring.is_abandoned() {
            return Err(MicrophoneError::StreamEnded.into());
        }
        let frame = self.status.frames.load(Ordering::Acquire);
        self.health.check(now, frame)
    }

    pub(super) fn check_failures(&self) -> Result<()> {
        if self.status.incomplete_frame.load(Ordering::Acquire) {
            return Err(MicrophoneError::IncompleteFrame.into());
        }
        if self.status.overrun.load(Ordering::Acquire) {
            return Err(MicrophoneError::Overrun.into());
        }
        if let Ok(error) = self.errors.try_recv() {
            return Err(MicrophoneError::Stream(Box::new(error)).into());
        }
        Ok(())
    }

    pub(super) fn drain_into(
        &mut self,
        pre_press: &mut PrePress,
        mut observe: impl FnMut(&[i16]) -> IdleObservation,
    ) -> Result<()> {
        let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
        loop {
            self.check_state()?;
            let Some(heard) = self.pop(&mut scratch)? else {
                return Ok(());
            };
            let first_kept = match observe(&scratch[..heard.samples]) {
                IdleObservation::Continue => 0,
                // The wake word stays out of the recording; the command that
                // follows it in the same chunk does not.
                IdleObservation::Detected { command_start } => {
                    pre_press.clear();
                    command_start
                }
            };
            pre_press.push(
                heard.skip(first_kept, self.rate).at,
                &scratch[first_kept..heard.samples],
            );
        }
    }
}

struct CaptureProducer {
    samples: Producer<i16>,
    blocks: Producer<HeardAt>,
    channels: u16,
    status: Arc<CaptureStatus>,
}

impl CaptureProducer {
    fn push<T>(&mut self, at: Duration, input: &[T])
    where
        T: Sample,
        i16: FromSample<T>,
    {
        let mut frames = input.chunks_exact(usize::from(self.channels));
        if !frames.remainder().is_empty() {
            self.status.incomplete_frame.store(true, Ordering::Release);
            return;
        }

        let frame_count = frames.len();
        if frame_count == 0 {
            return;
        }
        if self.samples.slots() < frame_count || self.blocks.is_full() {
            self.status.overrun.store(true, Ordering::Release);
            return;
        }

        let mut converted = [0_i16; DRAIN_BUFFER_SAMPLES];
        let mut converted_count = 0;
        for frame in &mut frames {
            converted[converted_count] = downmix(frame, self.channels);
            converted_count += 1;

            if converted_count == converted.len() {
                self.push_converted(&converted);
                converted_count = 0;
            }
        }
        self.push_converted(&converted[..converted_count]);
        let block = HeardAt {
            at,
            samples: frame_count,
        };
        if self.blocks.push(block).is_err() {
            self.status.overrun.store(true, Ordering::Release);
        }
        self.status
            .frames
            .fetch_add(frame_count as u64, Ordering::Release);
    }

    fn push_converted(&mut self, samples: &[i16]) {
        if self.samples.push_entire_slice(samples).is_err() {
            self.status.overrun.store(true, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct CaptureStatus {
    incomplete_frame: AtomicBool,
    overrun: AtomicBool,
    gap: AtomicBool,
    frames: AtomicU64,
}

struct StreamErrors {
    status: Arc<CaptureStatus>,
    failures: SyncSender<cpal::Error>,
}

impl StreamErrors {
    fn report(&self, error: cpal::Error) {
        // Core Audio keeps the stream running after an overload.
        if cfg!(target_os = "macos") && error.kind() == cpal::ErrorKind::Xrun {
            self.status.gap.store(true, Ordering::Release);
        } else {
            self.failures.try_send(error).ok();
        }
    }
}

fn sample_ring(
    sample_rate: u32,
    channels: u16,
    rate: OutputRate,
) -> Result<(CaptureProducer, StreamErrors, StreamInput)> {
    let capacity = duration_sample_count(SAMPLE_RING_DURATION, sample_rate)?;
    let (producer, consumer) = RingBuffer::new(capacity);
    let (block_producer, blocks) = RingBuffer::new(capacity.div_ceil(MIN_CALLBACK_FRAMES));
    let (converter, rate) = match rate {
        OutputRate::Canonical => (
            SampleRateConverter::to_canonical(sample_rate)?,
            CANONICAL_SAMPLE_RATE,
        ),
        OutputRate::Native => (SampleRateConverter::passthrough(), sample_rate),
    };
    let status = Arc::new(CaptureStatus::default());
    let (failures, errors) = sync_channel(1);

    Ok((
        CaptureProducer {
            samples: producer,
            blocks: block_producer,
            channels,
            status: Arc::clone(&status),
        },
        StreamErrors {
            status: Arc::clone(&status),
            failures,
        },
        StreamInput {
            ring: HeardRing::new(consumer, blocks, sample_rate),
            status,
            converter,
            rate,
            earliest: Duration::ZERO,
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
    device
        .build_input_stream(
            config.config(),
            move |input: &[T], info| producer.push(first_heard(info), input),
            move |error| errors.report(error),
            Some(STREAM_INITIALIZATION_TIMEOUT),
        )
        .map_err(|source| MicrophoneError::BuildStream(Box::new(source)).into())
}

fn first_heard(info: &InputCallbackInfo) -> Duration {
    let timestamp = info.timestamp();
    // On macOS cpal's `callback` is Core Audio's input time, which is when the
    // first sample was heard. Its `capture` is one buffer earlier than that.
    since_clock_start(if cfg!(target_os = "macos") {
        timestamp.callback
    } else {
        timestamp.capture
    })
}

fn since_clock_start(instant: StreamInstant) -> Duration {
    instant.duration_since(StreamInstant::ZERO)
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
    use crate::audio::capture::microphone::worker::RecordCommand;
    use crate::audio::recording::ends;
    use crate::audio::testing::Loudness;
    use crate::audio::{
        CANONICAL_SAMPLE_RATE, CaptureError, RecordingIssue, RecordingReader, StopSignal,
    };

    const START: Duration = Duration::from_secs(100);

    fn hear(input: &mut StreamInput, read: usize) -> Vec<(Duration, i16)> {
        let mut buffer = vec![0; read];
        let mut all = Vec::new();
        while let Some(heard) = input.pop(&mut buffer).unwrap() {
            for (index, &sample) in buffer[..heard.samples].iter().enumerate() {
                all.push((heard.at + duration_at(index as u64, input.rate()), sample));
            }
        }
        all
    }

    fn mono_stream(rate: u32) -> (CaptureProducer, StreamErrors, StreamInput) {
        sample_ring(rate, 1, OutputRate::Canonical).unwrap()
    }

    fn delivering(producer: &mut CaptureProducer, input: &mut StreamInput, since: Instant) {
        input.health.start(0);
        producer.push(Duration::ZERO, &[0_i16]);
        input.state_at(since).unwrap();
    }

    fn record(input: &mut StreamInput, stop: StopSignal) -> RecordingReader {
        record_from(input, &mut PrePress::new(), Duration::ZERO, stop)
    }

    fn record_from(
        input: &mut StreamInput,
        pre_press: &mut PrePress,
        earliest: Duration,
        stop: StopSignal,
    ) -> RecordingReader {
        record_with(input, pre_press, earliest, Duration::from_secs(10), stop)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn audio_resumes_after_an_overload_even_when_stop_arrives_at_the_same_time() {
        use std::cell::{Cell, RefCell};

        for stop_on_overload in [false, true] {
            let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
            producer.push(Duration::ZERO, &[16_384_i16]);
            let producer = RefCell::new(producer);
            let resumed = Cell::new(false);
            let stop = StopSignal::from_fn(move || {
                if resumed.replace(true) {
                    return true;
                }
                errors.report(cpal::ErrorKind::Xrun.into());
                producer.borrow_mut().push(Duration::ZERO, &[-16_384_i16]);
                stop_on_overload
            });

            let mut reader = record(&mut input, stop);
            reader.fill().unwrap();
            assert_eq!(reader.samples(), [0.5, -0.5]);
            assert_eq!(reader.issue(), Some(RecordingIssue::Gap));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_overload_before_the_press_leaves_the_recording_unmarked() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        errors.report(cpal::ErrorKind::Xrun.into());
        producer.push(Duration::ZERO, &[16_384_i16]);
        let mut reader = record(&mut input, StopSignal::from_fn(|| true));
        reader.fill().unwrap();
        assert_eq!(reader.samples(), [0.5]);
        assert_eq!(reader.issue(), None);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn an_overload_outside_core_audio_remains_a_capture_error() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(Duration::ZERO, &[16_384_i16]);
        errors.report(cpal::ErrorKind::Xrun.into());
        let mut reader = record(&mut input, StopSignal::from_fn(|| true));
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::Stream(_)))
        ));
        assert_eq!(reader.samples(), [0.5]);
        assert_eq!(reader.issue(), Some(RecordingIssue::Truncated));
    }

    #[test]
    fn device_loss_fails_capture_and_keeps_the_audio_already_recorded() {
        let (mut producer, errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(Duration::ZERO, &[16_384_i16; 16]);
        errors.report(cpal::ErrorKind::DeviceNotAvailable.into());
        let mut reader = record(&mut input, StopSignal::never());
        let Err(CaptureError::Microphone(MicrophoneError::Stream(cause))) = reader.fill() else {
            panic!("device loss must fail the recording");
        };
        assert_eq!(
            cause.downcast_ref::<cpal::Error>().unwrap().kind(),
            cpal::ErrorKind::DeviceNotAvailable
        );
        assert_eq!(reader.samples(), [0.5; 16]);
        assert_eq!(reader.issue(), Some(RecordingIssue::Truncated));
    }

    #[test]
    fn a_stall_fails_the_recording_and_keeps_its_audio() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        input.health.start(0);
        producer.push(Duration::ZERO, &[16_384_i16; 16]);
        input
            .state_at(Instant::now() - Duration::from_secs(3))
            .unwrap();
        let mut reader = record(&mut input, StopSignal::never());
        assert!(matches!(
            reader.fill(),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
        assert_eq!(reader.samples(), [0.5; 16]);
        assert_eq!(reader.issue(), Some(RecordingIssue::Truncated));
    }

    #[test]
    fn trickling_frames_cannot_keep_a_stalled_stream_alive() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let start = Instant::now();
        delivering(&mut producer, &mut input, start);
        for second in 1..=2 {
            producer.push(Duration::ZERO, &[0_i16; 16]);
            input.state_at(start + Duration::from_secs(second)).unwrap();
        }
        assert!(matches!(
            input.state_at(start + Duration::from_millis(2_002)),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
    }

    #[test]
    fn only_a_healthy_window_clears_prior_audio_loss() {
        let start = Instant::now();
        for (second_window, should_recover) in [(2, true), (3, false)] {
            let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
            delivering(&mut producer, &mut input, start);
            let frames = [0_i16; 2 * CANONICAL_SAMPLE_RATE as usize];
            producer.push(Duration::ZERO, &frames);
            let first = start + Duration::from_secs(3);
            input.state_at(first).unwrap();
            producer.push(Duration::ZERO, &frames);
            let second = first + Duration::from_secs(second_window);
            let result = input.state_at(second);
            if should_recover {
                result.unwrap();
                input
                    .state_at(second + Duration::from_millis(1_500))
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
    fn buffered_audio_covers_a_delayed_worker_but_is_not_counted_twice() {
        let (mut producer, _errors, mut input) = mono_stream(48_000);
        let start = Instant::now();
        delivering(&mut producer, &mut input, start);
        producer.push(Duration::ZERO, &[0_i16; 48_000 * 3]);
        let late = start + Duration::from_secs(3);
        input.state_at(late).unwrap();
        assert!(matches!(
            input.state_at(late + Duration::from_secs(2)),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
    }

    #[test]
    fn a_slow_start_is_not_a_stall_but_silence_after_audio_is() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        input.health.start(0);
        let first_audio = Instant::now() + Duration::from_secs(10);
        input.state_at(first_audio).unwrap();
        delivering(&mut producer, &mut input, first_audio);
        assert!(matches!(
            input.state_at(first_audio + Duration::from_secs(2)),
            Err(CaptureError::Microphone(MicrophoneError::StreamEnded))
        ));
    }

    #[test]
    fn discarding_buffered_audio_leaves_none_for_the_next_recording() {
        let (mut producer, _errors, mut input) = mono_stream(48_000);
        let mut output = vec![0_i16; 16_000];
        producer.push(Duration::ZERO, &[16_384_i16; 480]);
        assert_eq!(input.pop(&mut output).unwrap(), None);
        producer.push(Duration::ZERO, &[16_384_i16; 480]);

        input.discard_buffered();

        producer.push(START, &[0_i16; 48_000]);
        let next = input.pop(&mut output).unwrap().unwrap();
        assert_eq!(next.at, START);
        assert!(output[..next.samples].iter().all(|&sample| sample == 0));
    }

    #[test]
    fn each_sample_keeps_its_time_as_the_ring_wraps_and_reads_split_callbacks() {
        const CALLBACK: usize = 512;
        let rate = 44_100;
        let (mut producer, _errors, mut input) = sample_ring(rate, 1, OutputRate::Native).unwrap();
        let ring = duration_sample_count(SAMPLE_RING_DURATION, rate).unwrap();
        let mut heard = Vec::new();
        for callback in 0..2 * ring / CALLBACK + 2 {
            let first = callback * CALLBACK;
            let samples: [i16; CALLBACK] =
                std::array::from_fn(|index| ((first + index) % 30_000) as i16);
            producer.push(START + duration_at(first as u64, rate), &samples);
            if callback % 3 == 2 {
                heard.extend(hear(&mut input, 300));
            }
        }
        heard.extend(hear(&mut input, 300));

        assert!(heard.len() > 2 * ring);
        for (index, (at, sample)) in heard.into_iter().enumerate() {
            assert_eq!(usize::from(sample.unsigned_abs()), index % 30_000);
            let drift = at.abs_diff(START + duration_at(index as u64, rate));
            assert!(
                drift <= Duration::from_nanos(2),
                "sample {index}: {drift:?}"
            );
        }
    }

    #[test]
    fn a_dropped_callback_moves_the_times_after_it_and_no_block_spans_it() {
        const CALLBACK: Duration = Duration::from_millis(10);
        const DROPPED: u32 = 20;
        const CLICK: u32 = 40;
        for (rate, output) in [
            (16_000, OutputRate::Canonical),
            (44_100, OutputRate::Canonical),
            (48_000, OutputRate::Canonical),
            (8_000, OutputRate::Canonical),
            (48_000, OutputRate::Native),
        ] {
            let (mut producer, _errors, mut input) = sample_ring(rate, 1, output).unwrap();
            let frames = duration_sample_count(CALLBACK, rate).unwrap();
            for callback in (0..100).filter(|&callback| callback != DROPPED) {
                let mut samples = vec![0_i16; frames];
                if callback == CLICK {
                    samples[0] = 30_000;
                }
                producer.push(START + CALLBACK * callback, &samples);
            }

            let heard = hear(&mut input, 1_024);

            let lost = START + CALLBACK * DROPPED..START + CALLBACK * (DROPPED + 1);
            assert!(heard.iter().all(|(at, _)| !lost.contains(at)), "{rate}");
            assert!(heard.iter().any(|&(at, _)| at >= lost.end), "{rate}");
            assert!(heard.is_sorted_by_key(|&(at, _)| at), "{rate}");
            let (click, _) = heard
                .iter()
                .max_by_key(|(_, sample)| sample.unsigned_abs())
                .unwrap();
            let drift = click.abs_diff(START + CALLBACK * CLICK);
            assert!(drift < Duration::from_micros(63), "{rate}: {drift:?}");
        }
    }

    #[test]
    fn a_press_reaches_back_by_time_however_late_the_worker_answers() {
        const CALLBACK: Duration = Duration::from_millis(10);
        for rate in [16_000, 48_000] {
            let (mut producer, _errors, mut input) = mono_stream(rate);
            let frames = duration_sample_count(CALLBACK, rate).unwrap();
            let called = START + Duration::from_secs(4);
            let earliest = called - Duration::from_secs(1) + Duration::from_millis(3);
            // The resampler smears an edge by a few milliseconds.
            let quiet_from = earliest - Duration::from_millis(23);
            let push = |producer: &mut CaptureProducer, callbacks: std::ops::Range<u32>| {
                for callback in callbacks {
                    let at = START + CALLBACK * callback;
                    let level = if at < quiet_from { 16_384 } else { 0 };
                    producer.push(at, &vec![level; frames]);
                }
            };
            let mut pre_press = PrePress::new();
            push(&mut producer, 0..100);
            input
                .drain_into(&mut pre_press, |_| IdleObservation::Continue)
                .unwrap();
            assert!(!pre_press.samples().is_empty());
            push(&mut producer, 100..400);

            let mut reader = record_from(
                &mut input,
                &mut pre_press,
                earliest,
                StopSignal::from_fn(|| true),
            );

            reader.fill().unwrap();
            let kept = reader.samples();
            assert!(kept.iter().all(|sample| sample.abs() < 0.01), "{rate}");
            // Up to one resampler chunk still waits for more audio.
            let within_reach = 16_000 - 3 * 16;
            assert!(
                (within_reach - 700..=within_reach).contains(&kept.len()),
                "{rate}: {}",
                kept.len()
            );
        }
    }

    #[test]
    fn a_press_drops_only_the_pre_press_audio_beyond_its_reach() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let mut pre_press = PrePress::new();
        producer.push(START, &[16_384_i16; 160]);
        // A callback was lost here, so a count of samples would keep all of this audio.
        producer.push(START + Duration::from_secs(1), &[8_192_i16; 160]);
        input
            .drain_into(&mut pre_press, |_| IdleObservation::Continue)
            .unwrap();
        producer.push(START + Duration::from_millis(1_010), &[-8_192_i16; 160]);

        let mut reader = record_from(
            &mut input,
            &mut pre_press,
            START + Duration::from_millis(1_005),
            StopSignal::from_fn(|| true),
        );

        reader.fill().unwrap();
        assert_eq!(
            reader.samples(),
            [[0.25; 80].as_slice(), &[-0.25; 160]].concat()
        );
    }

    #[test]
    fn a_wake_word_start_keeps_the_whole_command_and_not_the_word() {
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let mut pre_press = PrePress::new();
        producer.push(START, &[16_384_i16; 160]);
        let mut callback = [16_384_i16; 160];
        callback[100..].fill(8_192);
        producer.push(START + Duration::from_millis(10), &callback);
        let mut observed = 0;
        input
            .drain_into(&mut pre_press, |_| {
                observed += 1;
                if observed == 2 {
                    IdleObservation::Detected { command_start: 100 }
                } else {
                    IdleObservation::Continue
                }
            })
            .unwrap();

        // The command starts 16.25 ms in.
        let mut reader = record_from(
            &mut input,
            &mut pre_press,
            START + Duration::from_micros(16_250),
            StopSignal::from_fn(|| true),
        );

        reader.fill().unwrap();
        assert_eq!(reader.samples(), [0.25; 60]);
    }

    #[test]
    fn downmix_averages_the_channels() {
        assert_eq!(downmix(&[1_000_i16, 3_000], 2), 2_000);
        assert_eq!(downmix(&[-400_i16, 0, 400, -800], 4), -200);
    }

    fn record_with(
        input: &mut StreamInput,
        pre_press: &mut PrePress,
        earliest: Duration,
        maximum_duration: Duration,
        stop: StopSignal,
    ) -> RecordingReader {
        let (reader, writer) = ends();
        let request = RecordCommand {
            mode: UntilStopped,
            writer,
            stop,
            called: Instant::now(),
        };
        let result = capture(
            input,
            &request,
            Loudness,
            pre_press,
            earliest,
            maximum_duration,
        );
        request.writer.close(result);
        reader
    }

    #[test]
    fn a_press_at_its_limit_finishes_cleanly_with_or_without_pre_press() {
        let limit = Duration::from_secs(1);
        for (held, too_early) in [(0, 0), (16_000, 0), (16_000, 6_000)] {
            let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
            let mut pre_press = PrePress::new();
            pre_press.push(START, &vec![8_192_i16; held]);
            producer.push(
                START + Duration::from_secs(1),
                &vec![16_384_i16; CANONICAL_SAMPLE_RATE as usize + 512],
            );

            let mut reader = record_with(
                &mut input,
                &mut pre_press,
                START + duration_at(too_early, CANONICAL_SAMPLE_RATE),
                limit,
                StopSignal::never(),
            );
            reader.fill().expect("reaching the limit finishes cleanly");

            assert_eq!(
                reader.samples().len(),
                held - too_early as usize + CANONICAL_SAMPLE_RATE as usize
            );
            assert_eq!(reader.issue(), None);
        }
    }

    #[test]
    fn a_stop_right_at_the_limit_caps_drain_tail_without_failing() {
        use std::cell::RefCell;

        let limit = Duration::from_millis(50);
        let limit_samples = crate::audio::canonical_samples(limit) as usize;
        let (mut producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        producer.push(Duration::ZERO, &vec![16_384_i16; limit_samples - 64]);
        let producer = RefCell::new(producer);
        let stop = StopSignal::from_fn(move || {
            // Arrives right as manual stop lands so `drain_tail` sees more than fits.
            producer
                .borrow_mut()
                .push(Duration::ZERO, &vec![16_384_i16; 256]);
            true
        });

        let mut reader = record_with(
            &mut input,
            &mut PrePress::new(),
            Duration::ZERO,
            limit,
            stop,
        );
        reader.fill().expect("drain_tail caps at the limit");

        assert_eq!(reader.samples().len(), limit_samples);
        assert_eq!(reader.issue(), None);
    }

    #[test]
    fn a_silent_stream_that_never_delivers_before_deadline_times_out() {
        let (_producer, _errors, mut input) = mono_stream(CANONICAL_SAMPLE_RATE);
        let limit = Duration::from_millis(40);

        let mut reader = record_with(
            &mut input,
            &mut PrePress::new(),
            Duration::ZERO,
            limit,
            StopSignal::never(),
        );

        assert!(matches!(
            reader.fill(),
            Err(CaptureError::DeadlineExceeded(d)) if d == limit
        ));
    }
}
