//! Bounded transfer from the microphone stream to the recording.

use std::collections::VecDeque;
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::capture::modes::{CaptureProgress, CaptureRecording, Room};
use crate::audio::limit::LimitedWriter;
use crate::audio::{CaptureError, StopSignal};
use crate::voice_activity::VoiceActivityDetector;

use super::Result;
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
    pre_press: &mut VecDeque<i16>,
    maximum_duration: Duration,
) -> Result<()> {
    let pre_press_samples = pre_press.len();
    let limited =
        LimitedWriter::with_extra_samples(maximum_duration, pre_press_samples, &request.writer)?;
    // Pre-press audio sits outside `maximum_duration`, so `room` caps only what
    // arrives during the press.
    let room = Room::new(
        limited
            .maximum_samples()
            .saturating_sub(pre_press_samples as u64),
    );
    let mut recording = CaptureRecording::new(limited, request.mode, vad);
    // An overload before the press isn't part of this recording.
    live.take_gap();
    let transferred = transfer(
        live,
        &mut recording,
        pre_press,
        room,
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
    pre_press: &mut VecDeque<i16>,
    mut room: Room,
    maximum_duration: Duration,
    stop: &StopSignal,
) -> Result<()> {
    let received_pre_press = !pre_press.is_empty();
    let reason = if prepend_pre_press(recording, pre_press)? == CaptureProgress::Complete {
        PumpEnd::Complete
    } else {
        pump(
            live,
            recording,
            &mut room,
            received_pre_press,
            maximum_duration,
            stop,
        )?
    };
    if matches!(reason, PumpEnd::ManualStop) {
        drain_tail(live, recording, &mut room)?;
    }
    live.check_failures()
}

/// Writes the samples still buffered when a manual stop lands, so the last
/// words before the stop are kept.
fn drain_tail<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    recording: &mut CaptureRecording<V>,
    room: &mut Room,
) -> Result<()> {
    let Some(limited) = recording.tail() else {
        return Ok(());
    };
    let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
    while !room.is_full()
        && let input @ [_, ..] = live.pop(&mut scratch)?
    {
        let fits = room.take(input.len());
        limited.push(&input[..fits])?;
    }
    Ok(())
}

fn prepend_pre_press<V: VoiceActivityDetector>(
    recording: &mut CaptureRecording<V>,
    pre_press: &mut VecDeque<i16>,
) -> Result<CaptureProgress> {
    let progress = recording.push(pre_press.make_contiguous())?;
    pre_press.clear();
    Ok(progress)
}

fn pump<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    recording: &mut CaptureRecording<V>,
    room: &mut Room,
    mut received_samples: bool,
    maximum_duration: Duration,
    stop: &StopSignal,
) -> Result<PumpEnd> {
    let deadline = Instant::now() + maximum_duration;
    let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
    loop {
        let input = live.pop(&mut scratch)?;
        received_samples |= !input.is_empty();
        if room.push(recording, input)? == CaptureProgress::Complete {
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
        if input.is_empty() {
            thread::park_timeout(EMPTY_BUFFER_WAIT);
        }
    }
}
