use std::time::{Duration, Instant};

use aria_kit::audio::CaptureError;

use crate::dictation::{DictationDelivery, DictationError, ExecutionControl};
use crate::hearing::HearingError;
use crate::stt::TranscriptionError;

pub(super) fn check_execution(control: &ExecutionControl) -> Result<(), DictationError> {
    if control.is_cancelled() {
        return Err(DictationError::Cancelled);
    }
    if control.deadline_expired() {
        return Err(DictationError::OverallTimeout(control.overall_timeout()));
    }
    Ok(())
}

/// A tracking failure on a press already cancelled or out of time ends it
/// as cancelled or timed out.
pub(super) fn hearing_failed(
    error: HearingError,
    control: &ExecutionControl,
    started_at: Instant,
) -> DictationError {
    match error {
        HearingError::Transcription(error) => log_transcription_error(error, control, started_at),
        HearingError::Tracking(error) => check_execution(control)
            .err()
            .unwrap_or_else(|| error.into()),
    }
}

pub(super) fn log_transcription_error(
    error: TranscriptionError,
    control: &ExecutionControl,
    stage_started: Instant,
) -> DictationError {
    let stage = match &error {
        TranscriptionError::Capture(_) => "recording",
        TranscriptionError::Model { .. }
        | TranscriptionError::Load { .. }
        | TranscriptionError::Inference { .. }
        | TranscriptionError::UnsupportedLanguage { .. }
        | TranscriptionError::UnsupportedBackend { .. }
        | TranscriptionError::UnsupportedDevice { .. }
        | TranscriptionError::NoNativeStream
        | TranscriptionError::NoDelegatedOperation
        | TranscriptionError::LoadPanicked
        | TranscriptionError::ModelUnavailable
        | TranscriptionError::Cancelled
        | TranscriptionError::NoSpeech
        | TranscriptionError::InvalidSegment
        | TranscriptionError::Processing(_)
        | TranscriptionError::Incomplete(_) => "transcription",
    };
    log_stage_error(
        stage,
        stage_started.elapsed(),
        map_transcription_error(error, control),
    )
}

fn map_transcription_error(
    error: TranscriptionError,
    control: &ExecutionControl,
) -> DictationError {
    if control.is_cancelled() {
        return DictationError::Cancelled;
    }
    match error {
        TranscriptionError::Cancelled if control.deadline_expired() => {
            DictationError::OverallTimeout(control.overall_timeout())
        }
        TranscriptionError::Capture(error) => map_capture_error(error, control),
        error => error.into(),
    }
}

pub(super) fn map_capture_error(error: CaptureError, control: &ExecutionControl) -> DictationError {
    if control.is_cancelled() {
        return DictationError::Cancelled;
    }
    match DictationError::from(error) {
        error @ DictationError::RecordingTimeout(_) => error,
        _ if control.deadline_expired() => {
            DictationError::OverallTimeout(control.overall_timeout())
        }
        error => error,
    }
}

pub(super) fn map_delivery_error(
    error: impl Into<DictationError>,
    control: &ExecutionControl,
) -> DictationError {
    if control.is_cancelled() {
        return DictationError::Cancelled;
    }
    match error.into() {
        DictationError::Cancelled if control.deadline_expired() => {
            DictationError::OverallTimeout(control.overall_timeout())
        }
        error => error,
    }
}

/// A focus change after text already landed stopped typing partway.
pub(super) fn stopped_partway<D: DictationDelivery>(
    error: DictationError,
    delivery: &D,
) -> DictationError {
    match error {
        DictationError::DeliveryTargetChanged | DictationError::NoTextField
            if delivery.typed().is_some() =>
        {
            DictationError::DeliveryInterrupted
        }
        error => error,
    }
}

pub(super) fn log_delivery_error(elapsed: Duration, error: DictationError) -> DictationError {
    log_stage_error("delivery", elapsed, error)
}

pub(super) fn log_stage_error(
    stage: &'static str,
    elapsed: Duration,
    error: DictationError,
) -> DictationError {
    tracing::info!(
        stage,
        status = error.status(),
        elapsed_ms = elapsed.as_millis(),
        "dictation stage finished"
    );
    error
}

pub(super) fn without_review(error: DictationError) -> DictationError {
    match error {
        DictationError::TranscriptionIncomplete(incomplete) if incomplete.review().is_some() => {
            DictationError::TranscriptionIncomplete(incomplete.without_review())
        }
        error => error,
    }
}
