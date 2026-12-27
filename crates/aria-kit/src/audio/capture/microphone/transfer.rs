//! Bounded transfer from the microphone stream to the recording.

use std::thread;
use std::time::{Duration, Instant};

use crate::audio::capture::modes::{CaptureProgress, CaptureRecording};
use crate::audio::limit::LimitedWriter;
use crate::audio::{CaptureError, StopSignal};
use crate::voice_activity::VoiceActivityDetector;

use super::Result;
use super::pre_press::PrePress;
use super::stream::{DRAIN_BUFFER_SAMPLES, StreamInput};
use super::worker::RecordCommand;

const EMPTY_BUFFER_WAIT: Duration = Duration::from_millis(10);

enum PumpEnd {
    Complete,
    ManualStop,
}

pub(super) fn capture<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    request: &RecordCommand,
    vad: V,
    pre_press: &mut PrePress,
    earliest: Duration,
    maximum_duration: Duration,
) -> Result<()> {
    pre_press.drop_before(earliest);
    live.skip_before(earliest);
    // Pre-press audio sits outside `maximum_duration`; adding its length here
    // leaves `maximum_duration` of room after `prepend_pre_press` consumes it.
    let held = pre_press.samples().len();
    let limited = LimitedWriter::with_extra_samples(maximum_duration, held, &request.writer)?;
    let mut recording = CaptureRecording::new(limited, request.mode, vad);
    // An overload before the press isn't part of this recording.
    live.take_gap();
    let transferred = transfer(
        live,
        &mut recording,
        pre_press,
        maximum_duration,
        &request.stop,
    );
    if live.take_gap() {
        tracing::warn!("a microphone overload left a gap in the recording");
        request.writer.mark_audio_gap();
    }
    transferred?;
    recording.finish()
}

fn transfer<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    recording: &mut CaptureRecording<V>,
    pre_press: &mut PrePress,
    maximum_duration: Duration,
    stop: &StopSignal,
) -> Result<()> {
    let received_pre_press = !pre_press.samples().is_empty();
    let reason = if prepend_pre_press(recording, pre_press)? == CaptureProgress::Complete {
        PumpEnd::Complete
    } else {
        pump(live, recording, received_pre_press, maximum_duration, stop)?
    };
    if matches!(reason, PumpEnd::ManualStop) {
        drain_tail(live, recording)?;
    }
    live.check_failures()
}

/// Writes the samples still buffered when a manual stop lands, so the last
/// words before the stop are kept.
fn drain_tail<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    recording: &mut CaptureRecording<V>,
) -> Result<()> {
    if !recording.accepts_tail() {
        return Ok(());
    }
    let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
    while let Some(heard) = live.pop(&mut scratch)? {
        if recording.push_tail(&scratch[..heard.samples])? == CaptureProgress::Complete {
            break;
        }
    }
    Ok(())
}

fn prepend_pre_press<V: VoiceActivityDetector>(
    recording: &mut CaptureRecording<V>,
    pre_press: &mut PrePress,
) -> Result<CaptureProgress> {
    let progress = recording.push(pre_press.samples())?;
    pre_press.clear();
    Ok(progress)
}

fn pump<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    recording: &mut CaptureRecording<V>,
    mut received_samples: bool,
    maximum_duration: Duration,
    stop: &StopSignal,
) -> Result<PumpEnd> {
    let deadline = Instant::now() + maximum_duration;
    let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
    loop {
        let samples = live.pop(&mut scratch)?.map_or(0, |heard| heard.samples);
        received_samples |= samples > 0;
        if recording.push(&scratch[..samples])? == CaptureProgress::Complete {
            return Ok(PumpEnd::Complete);
        }
        live.check_state()?;

        if stop.should_stop() {
            return Ok(PumpEnd::ManualStop);
        }
        if Instant::now() >= deadline {
            if !received_samples {
                return Err(CaptureError::DeadlineExceeded(maximum_duration));
            }
            tracing::info!(
                stage = "recording",
                "the recording reached its limit; keeping what arrived"
            );
            return Ok(PumpEnd::Complete);
        }
        if samples == 0 {
            thread::park_timeout(EMPTY_BUFFER_WAIT);
        }
    }
}
