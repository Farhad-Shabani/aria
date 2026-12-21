//! Bounded transfer from the microphone stream to the recording.

use std::collections::VecDeque;
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::CaptureError;
use crate::audio::capture::modes::{CaptureProgress, CaptureRecording};
use crate::audio::limit::LimitedWriter;
use crate::voice_activity::VoiceActivityDetector;

use super::Result;
use super::stream::{DRAIN_BUFFER_SAMPLES, StreamInput};
use super::worker::RecordCommand;

const EMPTY_BUFFER_WAIT: Duration = Duration::from_millis(10);

pub(super) fn capture<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    request: &RecordCommand,
    vad: V,
    pre_press: &mut VecDeque<i16>,
    maximum_duration: Duration,
) -> Result<()> {
    let limited = LimitedWriter::new(maximum_duration, &request.writer)?;
    let mut recording = CaptureRecording::new(limited, request.mode, vad);
    let progress = recording.push(pre_press.make_contiguous());
    pre_press.clear();
    let result = progress
        .and_then(|progress| pump(live, request, &mut recording, progress, maximum_duration));
    live.discard_partial();
    result?;
    recording.finish()
}

fn pump<V: VoiceActivityDetector>(
    live: &mut StreamInput,
    request: &RecordCommand,
    recording: &mut CaptureRecording<V>,
    mut progress: CaptureProgress,
    maximum_duration: Duration,
) -> Result<()> {
    let deadline = Instant::now() + maximum_duration;
    let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
    let mut stopped = false;
    loop {
        // Faults reported during the final drain belong to the idle stream.
        let (state, mut buffered) = live.snapshot(&request.writer);
        if let Err(error) = state {
            if progress == CaptureProgress::Continue
                && let Err(tail_error) = buffered.finish(|samples| recording.push(samples))
            {
                tracing::warn!(%tail_error, "could not keep all buffered microphone audio");
            }
            return Err(error);
        }
        if stopped || progress == CaptureProgress::Complete {
            if let Some(limited) = recording.tail() {
                return buffered.finish(|samples| {
                    limited.push(samples)?;
                    Ok(CaptureProgress::Continue)
                });
            }
            if stopped {
                return buffered.finish(|samples| recording.push(samples));
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(CaptureError::DeadlineExceeded(maximum_duration));
        }
        let input = buffered.pop(&mut scratch)?;
        progress = recording.push(input)?;
        stopped = progress == CaptureProgress::Continue && request.stop.should_stop();
        if input.is_empty() && !stopped {
            thread::park_timeout(EMPTY_BUFFER_WAIT);
        }
    }
}
