//! Translation between generated wire messages and domain types.

use super::wire;
use super::wire::get_system_transcription_status_response::Ending as StatusEnding;
use crate::daemon::relay::{
    Invite, PairedPhone, PairedWatch, PhoneText, RelayStage, TypedPhoneText,
};
use crate::daemon::{
    CurrentMicrophone, ExecutableState, OwedNote, PhoneCommand, PhoneRecordingId, PhoneRequest,
    RecordingNotice, SessionEvent, UnsavedListing,
};
use aria_assistant::chat::{
    AskCall, AssistantKind, AssistantModel, AssistantReadiness, AssistantStatus, BrowserOpener,
    ChatChoice, ChatGuide, ChatReply, ChatStage, ChatStageKind, ChatTarget, CheckedAssistant,
    CliAssistant, CommandLineApp, DeliverCall, FoundModelServer, Instructions, ModelGroup,
    ModelSource, PendingAsk, PromptCall, PromptChoice, PromptInput, Quoted, SignInMethod,
    SignInProgress, Step, Ticket,
};
use aria_assistant::prompts::{NewSource, PromptContents, PromptDraft, PromptSource, Replacement};
use aria_kit::audio::{
    AutoStop, AutoStopError, InputDevice, InputDeviceId, RecordingIssue, SilenceDuration,
    SilenceDurationError,
};
use aria_kit::synthesis::{
    SpeakingRate, SpeakingRateError, SpeechText, SpeechTextError, Voice, VoiceError,
};
use aria_platform::app_audio::App;
#[cfg(target_os = "macos")]
use aria_platform::delivery::{
    CompositionAction, CompositionEnd, CompositionOutcome, InputMethodCommand,
};
use aria_platform::delivery::{OutputMode, Placement, Rect};
use aria_platform::hotkey::{AriaKey, Combo, HotkeyState};
use aria_settings::config::AssistantId;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{
    AfterCall, ApplicationId, ApplicationOverride, ApplicationOverrides, ApplicationOverridesPatch,
    AudioRetention, ChatKey, ChatName, ChatNameError, Chord, ChordError, DeliveryMode,
    DictationOverrides, LocalProvider, Modifiers, OverrideError, Position, Prompt, PromptError,
    PromptId, PromptKind, Prompts, Quote, QuoteError, Settings, SettingsFault, SettingsPatch,
    SettingsSnapshot, SettingsStatus, Shortcut, StreamingSupport, StreamingUnavailable,
    StreamingUnavailableOutput, UpdateResult,
};
use aria_voice::dictation::{
    CaptionSnapshot, CapturedMicrophone, Delivered, DeliveryOutcome, DictationEvent,
    DictationOutcome, DictationRequest, DictationResult, DictationRoute, DictationStage,
    EscapeRule, GhostSnapshot, HeardSpeaker, Loudness, MicLevel, RecordingDevice, RecordingId,
    RecordingOrigin, StopMode, TranscriptRoute, VocabularyReadiness,
};
use aria_voice::enrollment::{
    EnrolledSpeaker, EnrollmentRequest, EnrollmentResult, EnrollmentStage,
};
use aria_voice::history::{ChatPage, ChatQuery, ClearHistoryResult, PromptResult};
use aria_voice::speaker::{Role, SpeakerName, SpeakerNameError};
use aria_voice::speech::{SpeechOutcome, SpeechRequest, SpeechStage};
use aria_voice::stt::LanguageCodeError;
use aria_voice::system_transcription::sessions::{
    AudioSaving, FinalPass, NameSource, SavedSession, SavedState, SessionTranscript,
};
use aria_voice::system_transcription::unsaved::{CopiedText, UnsavedText};
use aria_voice::system_transcription::{
    Answer, CallAlert, Ended, FlowSnapshot, LinePlacement, MicrophoneState, ParagraphJoin,
    Question, QuestionKind, SegmentSpeaker, SessionStage, Side, SideLevel, SpeakerModel,
    StopReason, SystemTranscriptionSnapshot, SystemTranscriptionStage, SystemTranscriptionStarted,
    SystemTranscriptionStopped, TextOnly, TranscriptLine, TranscriptSaving,
};
use prost::Message;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tonic::Status;

mod inference;
mod stats;

// Handlers and the client speak domain types; every wire message and status
// is assembled through the conversions here. A handler builds a wire message
// by hand only when it is empty or carries one scalar the call returned.

/// `grpc-status-details-bin` carries a `google.rpc.Status` by convention.
const RPC_ERROR_TYPE_URL: &str = "type.googleapis.com/aria.daemon.v1.RpcError";

/// The message goes into the trailer three times: `grpc-message`, the status
/// details and the `RpcError`. A client caps that header list, so past the cap
/// the verdict is dropped, and far past it the connection closes.
const MAX_FAILURE_MESSAGE_BYTES: usize = 1024;

/// The status code is the lossy projection; the exact Aria code rides in the
/// status details as a `google.rpc.Status` holding one packed `RpcError`.
pub(crate) fn failure_status(mut failure: RpcFailure) -> Status {
    bound_message(&mut failure.message);
    let code = grpc_code(failure.code);
    let error = wire::RpcError::from(failure.clone());
    let details = tonic_types::pb::Status {
        code: i32::from(code),
        message: failure.message.clone(),
        details: vec![prost_types::Any {
            type_url: RPC_ERROR_TYPE_URL.to_owned(),
            value: error.encode_to_vec(),
        }],
    };
    Status::with_details(code, failure.message, details.encode_to_vec().into())
}

fn wire_time(since_epoch: Duration) -> prost_types::Timestamp {
    (UNIX_EPOCH + since_epoch).into()
}

/// How long after the Unix epoch a wire time is. A time before it is refused.
fn since_epoch(
    time: Option<prost_types::Timestamp>,
    field: &'static str,
) -> Result<Duration, ProtocolError> {
    let time = time.ok_or(ProtocolError::MissingBody(field))?;
    SystemTime::try_from(time)
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .ok_or(ProtocolError::OutOfRange(field))
}

fn wire_duration(duration: Duration) -> prost_types::Duration {
    // Only a span past `i64::MAX` seconds fails, and nothing sent is that long.
    prost_types::Duration::try_from(duration).unwrap_or(prost_types::Duration {
        seconds: i64::MAX,
        nanos: 999_999_999,
    })
}

/// A wire duration, refusing a negative one.
fn duration(
    duration: prost_types::Duration,
    field: &'static str,
) -> Result<Duration, ProtocolError> {
    Duration::try_from(duration).map_err(|_| ProtocolError::OutOfRange(field))
}

fn millis(duration: Duration, field: &'static str) -> Result<u64, ProtocolError> {
    u64::try_from(duration.as_millis()).map_err(|_| ProtocolError::OutOfRange(field))
}

fn bound_message(message: &mut String) {
    if message.len() <= MAX_FAILURE_MESSAGE_BYTES {
        return;
    }
    let ellipsis = "…";
    let mut end = MAX_FAILURE_MESSAGE_BYTES - ellipsis.len();
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message.truncate(end);
    message.push_str(ellipsis);
}

impl From<RpcFailure> for wire::RpcError {
    fn from(failure: RpcFailure) -> Self {
        Self {
            code: error_code_to_wire(failure.code),
            message: failure.message,
            settings_position: failure.settings_position.map(wire::SettingsPosition::from),
        }
    }
}

impl TryFrom<wire::RpcError> for RpcFailure {
    type Error = ProtocolError;

    fn try_from(error: wire::RpcError) -> Result<Self, Self::Error> {
        Ok(Self::new(error_code_from_wire(error.code)?, error.message)
            .with_settings_position(error.settings_position.map(Position::from)))
    }
}

fn grpc_code(code: RpcErrorCode) -> tonic::Code {
    match code {
        RpcErrorCode::InvalidRequest => tonic::Code::InvalidArgument,
        RpcErrorCode::Busy | RpcErrorCode::PayloadTooLarge | RpcErrorCode::HistoryFull => {
            tonic::Code::ResourceExhausted
        }
        RpcErrorCode::Cancelled => tonic::Code::Cancelled,
        RpcErrorCode::Unauthenticated => tonic::Code::Unauthenticated,
        RpcErrorCode::Unsupported => tonic::Code::Unimplemented,
        RpcErrorCode::ShuttingDown
        | RpcErrorCode::HistoryUnavailable
        | RpcErrorCode::StatsUnavailable => tonic::Code::Unavailable,
        RpcErrorCode::OverallTimeout
        | RpcErrorCode::RecordingTimeout
        | RpcErrorCode::DeliveryTimeout
        | RpcErrorCode::SpeechTimeout
        | RpcErrorCode::AssistantTimeout => tonic::Code::DeadlineExceeded,
        RpcErrorCode::HistoryAudioUnavailable
        | RpcErrorCode::HistoryProjectUnavailable
        | RpcErrorCode::HistoryEntryEmpty
        | RpcErrorCode::HistoryTranscriptUnreadable
        | RpcErrorCode::NoSpeech
        | RpcErrorCode::SpeakerNoSpeech
        | RpcErrorCode::SpeakerModelMissing
        | RpcErrorCode::SpeakerInconsistentSamples
        | RpcErrorCode::SystemTranscriptionUnsupportedOs
        | RpcErrorCode::AssistantUnavailable
        | RpcErrorCode::AssistantSignedOut
        | RpcErrorCode::PromptUnreadable
        | RpcErrorCode::PromptsFull
        | RpcErrorCode::ApplicationExcluded
        | RpcErrorCode::NoTextField
        | RpcErrorCode::SpeechModelUnavailable
        | RpcErrorCode::TranscriptionIncomplete
        | RpcErrorCode::SettingsInvalid => tonic::Code::FailedPrecondition,
        RpcErrorCode::SpeakerAlreadyEnrolled | RpcErrorCode::ChatNameTaken => {
            tonic::Code::AlreadyExists
        }
        RpcErrorCode::HistoryMissing
        | RpcErrorCode::UnsavedTranscriptMissing
        | RpcErrorCode::PromptMissing
        | RpcErrorCode::SpeakerNotEnrolled
        | RpcErrorCode::VoiceUnavailable => tonic::Code::NotFound,
        RpcErrorCode::SystemTranscriptionPermissionDenied | RpcErrorCode::PermissionDenied => {
            tonic::Code::PermissionDenied
        }
        RpcErrorCode::DeliveryTargetChanged
        | RpcErrorCode::DeliveryInterrupted
        | RpcErrorCode::PromptChanged
        | RpcErrorCode::AssistantChanged
        | RpcErrorCode::SessionChanged
        | RpcErrorCode::HistoryChanged => tonic::Code::Aborted,
        RpcErrorCode::Internal
        | RpcErrorCode::CaptureFailed
        | RpcErrorCode::TranscriptionFailed
        | RpcErrorCode::DeliveryFailed
        | RpcErrorCode::SynthesisFailed
        | RpcErrorCode::PlaybackFailed
        | RpcErrorCode::AssistantFailed
        | RpcErrorCode::SystemTranscriptionCaptureFailed
        | RpcErrorCode::SpeakerProfileWriteFailed
        | RpcErrorCode::PromptWriteFailed
        | RpcErrorCode::DurabilityUnconfirmed => tonic::Code::Internal,
        RpcErrorCode::Unknown(_) => tonic::Code::Unknown,
    }
}

/// What a status without an Aria failure tells a consumer: the transport
/// gave out, or the daemon does not know the method. Everything else is
/// `Other`, so no consumer learns a gRPC code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportFailure {
    Unavailable,
    Unimplemented,
    DeadlineExceeded,
    Cancelled,
    Other,
}

/// The inverse of `grpc_code` for the categories a consumer may act on.
pub(crate) fn transport_failure(code: tonic::Code) -> TransportFailure {
    match code {
        tonic::Code::Unavailable => TransportFailure::Unavailable,
        tonic::Code::Unimplemented => TransportFailure::Unimplemented,
        tonic::Code::DeadlineExceeded => TransportFailure::DeadlineExceeded,
        tonic::Code::Cancelled => TransportFailure::Cancelled,
        tonic::Code::Ok
        | tonic::Code::Unknown
        | tonic::Code::InvalidArgument
        | tonic::Code::NotFound
        | tonic::Code::AlreadyExists
        | tonic::Code::PermissionDenied
        | tonic::Code::ResourceExhausted
        | tonic::Code::FailedPrecondition
        | tonic::Code::Aborted
        | tonic::Code::OutOfRange
        | tonic::Code::Internal
        | tonic::Code::DataLoss
        | tonic::Code::Unauthenticated => TransportFailure::Other,
    }
}

/// The Aria failure a status carries, when its details hold one.
pub(crate) fn rpc_failure(status: &Status) -> Option<RpcFailure> {
    let details = status.details();
    if details.is_empty() {
        return None;
    }
    let details = tonic_types::pb::Status::decode(details).ok()?;
    let packed = details
        .details
        .iter()
        .find(|any| any.type_url == RPC_ERROR_TYPE_URL)?;
    let error = wire::RpcError::decode(packed.value.as_slice()).ok()?;
    error.try_into().ok()
}

impl From<DictationOutcome> for wire::StartDictationResponse {
    fn from(outcome: DictationOutcome) -> Self {
        let body = match outcome {
            DictationOutcome::Completed(result) => {
                wire::start_dictation_response::Body::Result(wire::DictationResult {
                    text: result.text,
                    own_voice: result.own_voice,
                })
            }
            DictationOutcome::StopAccepted => {
                wire::start_dictation_response::Body::StopAccepted(wire::DictationStopAccepted {})
            }
        };
        Self { body: Some(body) }
    }
}

impl From<DictationStage> for wire::StartDictationResponse {
    fn from(stage: DictationStage) -> Self {
        Self {
            body: Some(wire::start_dictation_response::Body::Progress(stage.into())),
        }
    }
}

impl From<UpdateResult> for wire::UpdateSettingsResponse {
    fn from(update: UpdateResult) -> Self {
        let (result, restart_required) = match update {
            UpdateResult::Updated {
                snapshot,
                restart_required,
            } => (
                wire::update_settings_response::Result::Snapshot((&snapshot).into()),
                restart_required,
            ),
            UpdateResult::Conflict(current) => (
                wire::update_settings_response::Result::Conflict(wire::SettingsConflict {
                    current: Some((&current).into()),
                }),
                Vec::new(),
            ),
        };
        Self {
            result: Some(result),
            restart_required,
        }
    }
}

impl TryFrom<wire::UpdateSettingsResponse> for UpdateResult {
    type Error = ProtocolError;

    fn try_from(response: wire::UpdateSettingsResponse) -> Result<Self, Self::Error> {
        match response.result {
            Some(wire::update_settings_response::Result::Snapshot(snapshot)) => Ok(Self::Updated {
                snapshot: snapshot.try_into()?,
                restart_required: response.restart_required,
            }),
            Some(wire::update_settings_response::Result::Conflict(conflict)) => {
                let current = conflict
                    .current
                    .ok_or(ProtocolError::MissingBody("settings conflict snapshot"))?;
                Ok(Self::Conflict(current.try_into()?))
            }
            None => Err(ProtocolError::MissingBody("settings update response")),
        }
    }
}

impl From<Position> for wire::SettingsPosition {
    fn from(position: Position) -> Self {
        Self {
            line: u32::try_from(position.line).unwrap_or(u32::MAX),
            column: u32::try_from(position.column).unwrap_or(u32::MAX),
        }
    }
}

impl From<wire::SettingsPosition> for Position {
    fn from(position: wire::SettingsPosition) -> Self {
        Self {
            line: usize::try_from(position.line).unwrap_or(usize::MAX),
            column: usize::try_from(position.column).unwrap_or(usize::MAX),
        }
    }
}

impl From<&SettingsStatus> for wire::GetSettingsStatusResponse {
    fn from(status: &SettingsStatus) -> Self {
        Self {
            status: Some(status.into()),
        }
    }
}

impl TryFrom<wire::GetSettingsStatusResponse> for SettingsStatus {
    type Error = ProtocolError;

    fn try_from(response: wire::GetSettingsStatusResponse) -> Result<Self, Self::Error> {
        response
            .status
            .map(Self::from)
            .ok_or(ProtocolError::MissingBody("settings status"))
    }
}

impl From<Option<HotkeyState>> for wire::GetHotkeyStatusResponse {
    fn from(state: Option<HotkeyState>) -> Self {
        let state = match state {
            None => wire::HotkeyState::Unspecified,
            Some(HotkeyState::Armed) => wire::HotkeyState::Armed,
            Some(HotkeyState::AwaitingPermission) => wire::HotkeyState::AwaitingPermission,
            Some(HotkeyState::AwaitingListenAccess) => wire::HotkeyState::AwaitingListenAccess,
            Some(HotkeyState::Refused) => wire::HotkeyState::Refused,
            Some(HotkeyState::KeyUnavailable) => wire::HotkeyState::KeyUnavailable,
        };
        Self {
            state: state.into(),
        }
    }
}

impl From<Option<ExecutableState>> for wire::GetDaemonStatusResponse {
    fn from(state: Option<ExecutableState>) -> Self {
        let executable = match state {
            None => wire::ExecutableState::Unspecified,
            Some(ExecutableState::Current) => wire::ExecutableState::Current,
            Some(ExecutableState::Replaced) => wire::ExecutableState::Replaced,
        };
        Self {
            executable: executable.into(),
        }
    }
}

/// None while the daemon doesn't know.
pub(crate) fn executable_state(
    response: &wire::GetDaemonStatusResponse,
) -> Option<ExecutableState> {
    match response.executable() {
        wire::ExecutableState::Unspecified => None,
        wire::ExecutableState::Current => Some(ExecutableState::Current),
        wire::ExecutableState::Replaced => Some(ExecutableState::Replaced),
    }
}

/// None while the daemon doesn't know, and for a state newer than this build.
pub(crate) fn hotkey_state(response: &wire::GetHotkeyStatusResponse) -> Option<HotkeyState> {
    match response.state() {
        wire::HotkeyState::Unspecified => None,
        wire::HotkeyState::Armed => Some(HotkeyState::Armed),
        wire::HotkeyState::AwaitingPermission => Some(HotkeyState::AwaitingPermission),
        wire::HotkeyState::AwaitingListenAccess => Some(HotkeyState::AwaitingListenAccess),
        wire::HotkeyState::Refused => Some(HotkeyState::Refused),
        wire::HotkeyState::KeyUnavailable => Some(HotkeyState::KeyUnavailable),
    }
}

impl From<ClearHistoryResult> for wire::ClearHistoryResponse {
    fn from(result: ClearHistoryResult) -> Self {
        Self {
            deleted_entry_count: result.deleted_entries,
            audio_cleanup_pending: result.cleanup_pending,
        }
    }
}

impl From<Option<aria_voice::history::HistorySection>> for wire::ClearHistoryRequest {
    fn from(section: Option<aria_voice::history::HistorySection>) -> Self {
        Self {
            section: section.map(|section| wire::HistorySection::from(section) as i32),
        }
    }
}

impl From<wire::ClearHistoryResponse> for ClearHistoryResult {
    fn from(response: wire::ClearHistoryResponse) -> Self {
        Self {
            deleted_entries: response.deleted_entry_count,
            cleanup_pending: response.audio_cleanup_pending,
        }
    }
}

impl From<wire::DictationResult> for DictationResult {
    fn from(result: wire::DictationResult) -> Self {
        Self {
            text: result.text,
            own_voice: result.own_voice,
        }
    }
}

/// Saturates: a quiet limit past `u32::MAX` ms (49 days) reads as that.
fn millis_u32(duration: std::time::Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

impl From<RelayStage> for wire::RelayEvent {
    fn from(outcome: RelayStage) -> Self {
        let mut event = Self::default();
        let stage = match outcome {
            RelayStage::Recording { quiet_limit } => {
                event.quiet_limit_ms = millis_u32(quiet_limit);
                wire::RelayStage::Recording
            }
            RelayStage::Continued { taken, quiet_limit } => {
                event.taken_bytes = taken;
                event.quiet_limit_ms = millis_u32(quiet_limit);
                wire::RelayStage::Continued
            }
            RelayStage::Transcribing => wire::RelayStage::Transcribing,
            RelayStage::Completed {
                text,
                delivered,
                history_enabled,
                return_offer,
            } => {
                event.set_delivered(delivered, &text);
                event.text = text;
                event.history_enabled = Some(history_enabled);
                event.return_offer = return_offer.map(|offered| wire::ReturnOffer {
                    application_name: offered.application_name,
                    lifetime_ms: Some(millis_u32(offered.lifetime)),
                });
                wire::RelayStage::Completed
            }
            RelayStage::CompletedAndSubmitted {
                text,
                delivered,
                history_enabled,
            } => {
                event.set_delivered(delivered, &text);
                event.text = text;
                event.history_enabled = Some(history_enabled);
                event.submitted = true;
                wire::RelayStage::Completed
            }
            RelayStage::NoSpeech => wire::RelayStage::NoSpeech,
            RelayStage::OfferTaken => wire::RelayStage::OfferTaken,
        };
        event.stage = stage as i32;
        event
    }
}

impl wire::RelayEvent {
    fn set_delivered(&mut self, delivered: Option<Delivered>, text: &str) {
        self.delivery = delivery_outcome_code(delivered.map(|delivered| delivered.outcome)) as i32;
        self.word_count = aria_voice::dictation::delivered_words(delivered, || {
            aria_voice::dictation::word_count(text)
        });
    }
}

impl TryFrom<Invite> for wire::IssueInviteResponse {
    type Error = ProtocolError;

    fn try_from(invite: Invite) -> Result<Self, Self::Error> {
        Ok(Self {
            instance_name: invite.instance,
            code: invite.code.raw().to_owned(),
            fingerprint: invite.fingerprint.to_vec(),
            expires_in: Some(wire_duration(invite.expires_in)),
            pairing_count: invite.pairing_count,
        })
    }
}

impl From<PairedPhone> for wire::PairedPhone {
    fn from(phone: PairedPhone) -> Self {
        let (hardware_model, pair_time) = match phone.record {
            Some(record) => (
                record.hardware_model.map(String::from).unwrap_or_default(),
                Some(record.paired_at.into()),
            ),
            None => (String::new(), None),
        };
        Self {
            fingerprint: phone.fingerprint.to_vec(),
            hardware_model,
            pair_time,
            watch: phone.watch.map(Into::into),
        }
    }
}

impl From<PairedWatch> for wire::PairedWatch {
    fn from(watch: PairedWatch) -> Self {
        Self {
            fingerprint: watch.fingerprint.to_vec(),
            hardware_model: watch.hardware_model.map(String::from).unwrap_or_default(),
            pair_time: Some(watch.paired_at.into()),
        }
    }
}

impl From<Vec<PairedPhone>> for wire::ListPhonesResponse {
    fn from(phones: Vec<PairedPhone>) -> Self {
        Self {
            phones: phones.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<&SettingsStatus> for wire::SettingsStatus {
    fn from(status: &SettingsStatus) -> Self {
        Self {
            fault: status.fault.as_ref().map(|fault| wire::SettingsFault {
                message: fault.message.clone(),
                position: fault.position.map(Into::into),
            }),
            restart_required: status.restart_required.clone(),
            reverted: status.reverted.clone(),
            revision: status.revision,
        }
    }
}

impl From<wire::SettingsStatus> for SettingsStatus {
    fn from(status: wire::SettingsStatus) -> Self {
        Self {
            fault: status.fault.map(|fault| SettingsFault {
                message: fault.message,
                position: fault.position.map(Into::into),
            }),
            restart_required: status.restart_required,
            reverted: status.reverted,
            revision: status.revision,
        }
    }
}

impl From<&SettingsStatus> for wire::Event {
    fn from(status: &SettingsStatus) -> Self {
        Self {
            payload: Some(wire::event::Payload::Settings(status.into())),
        }
    }
}

impl From<Combo> for wire::Event {
    fn from(combo: Combo) -> Self {
        Self {
            payload: Some(wire::event::Payload::Hotkey(wire::HotkeyEvent {
                combo: wire::ShortcutCombo::from(combo).into(),
            })),
        }
    }
}

impl From<Combo> for wire::ShortcutCombo {
    fn from(combo: Combo) -> Self {
        match combo {
            Combo::Shift => Self::Shift,
            Combo::Command => Self::Command,
        }
    }
}

impl WireEnum for wire::BuiltInPrompt {
    type Domain = PromptChoice;

    fn into_domain(self) -> Option<PromptChoice> {
        match self {
            Self::Unspecified => None,
            Self::Note => Some(PromptChoice::BuiltInNote),
        }
    }
}

impl WireEnum for wire::ShortcutCombo {
    type Domain = Combo;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Shift => Some(Combo::Shift),
            Self::Command => Some(Combo::Command),
            Self::Unspecified => None,
        }
    }
}

impl From<DictationStage> for wire::Event {
    fn from(stage: DictationStage) -> Self {
        Self {
            payload: Some(wire::event::Payload::Dictation(stage.into())),
        }
    }
}

impl From<DictationEvent> for wire::Event {
    fn from(event: DictationEvent) -> Self {
        match event {
            DictationEvent::Stage(stage) => stage.into(),
            DictationEvent::Caption(caption) => Self {
                payload: Some(wire::event::Payload::Caption(caption.into())),
            },
            DictationEvent::Ghost(ghost) => Self {
                payload: Some(wire::event::Payload::Ghost(ghost.into())),
            },
            DictationEvent::RecordingCaret { recording, caret } => Self {
                payload: Some(wire::event::Payload::RecordingCaret(wire::RecordingCaret {
                    recording_id: recording.0,
                    caret: caret.map(Into::into),
                })),
            },
            DictationEvent::Level(level) => Self {
                payload: Some(wire::event::Payload::Level(level.into())),
            },
        }
    }
}

impl From<CaptionSnapshot> for wire::CaptionSnapshot {
    fn from(caption: CaptionSnapshot) -> Self {
        Self {
            recording_id: caption.recording.0,
            finalized: caption.finalized.to_string(),
            provisional: caption.provisional.to_string(),
            ended: caption.ended,
        }
    }
}

impl From<GhostSnapshot> for wire::GhostSnapshot {
    fn from(ghost: GhostSnapshot) -> Self {
        Self {
            recording_id: ghost.recording.0,
            text: ghost.text.to_string(),
            placement: ghost.placement.map(Into::into),
            typed_scalars: ghost.typed_scalars,
        }
    }
}

impl From<Placement> for wire::Placement {
    fn from(placement: Placement) -> Self {
        let (font_name, font_size) = placement
            .font
            .map_or((String::new(), 0.0), |font| (font.name, font.size));
        Self {
            caret: Some(placement.caret.into()),
            field: placement.field.map(Into::into),
            font_name,
            font_size,
        }
    }
}

impl From<Rect> for wire::Rect {
    fn from(rect: Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

impl From<MicLevel> for wire::MicLevel {
    fn from(level: MicLevel) -> Self {
        Self {
            recording_id: level.recording.0,
            level: level.level,
        }
    }
}

impl From<SpeechStage> for wire::Event {
    fn from(stage: SpeechStage) -> Self {
        Self {
            payload: Some(wire::event::Payload::Speech(stage.into())),
        }
    }
}

impl From<ChatStage> for wire::Event {
    fn from(stage: ChatStage) -> Self {
        Self {
            payload: Some(wire::event::Payload::Chat(stage.into())),
        }
    }
}

impl From<ChatStage> for wire::ChatEvent {
    fn from(stage: ChatStage) -> Self {
        let ticket = stage.ticket.0;
        let assistant_id = wire::AssistantId::from(stage.assistant_id) as i32;
        match stage.kind {
            ChatStageKind::Working(step) => {
                let skill = match &step {
                    Step::Skill(name) => name.clone(),
                    _ => String::new(),
                };
                Self {
                    stage: wire::ChatStage::Working as i32,
                    error_code: 0,
                    ticket,
                    text: String::new(),
                    error_message: String::new(),
                    assistant_id,
                    step: step_to_wire(step),
                    skill,
                    copied: false,
                    history_entry_id: None,
                }
            }
            ChatStageKind::Replied(ChatReply {
                text,
                delivery_error,
                copied,
                history_entry_id,
            }) => Self {
                stage: wire::ChatStage::Replied as i32,
                error_code: delivery_error.map_or(0, error_code_to_wire),
                ticket,
                text,
                error_message: String::new(),
                assistant_id,
                step: 0,
                skill: String::new(),
                copied,
                history_entry_id,
            },
            ChatStageKind::Failed {
                code,
                message,
                history_entry_id,
            } => Self {
                stage: wire::ChatStage::Failed as i32,
                error_code: error_code_to_wire(code),
                ticket,
                text: String::new(),
                error_message: message,
                assistant_id,
                step: 0,
                skill: String::new(),
                copied: false,
                history_entry_id,
            },
        }
    }
}

impl TryFrom<&wire::ChatEvent> for ChatStage {
    type Error = ProtocolError;

    fn try_from(event: &wire::ChatEvent) -> Result<Self, Self::Error> {
        let kind = match wire::ChatStage::try_from(event.stage) {
            Ok(wire::ChatStage::Working) => {
                ChatStageKind::Working(step_from_wire(event.step, &event.skill)?)
            }
            Ok(wire::ChatStage::Replied) => ChatStageKind::Replied(ChatReply {
                text: event.text.clone(),
                delivery_error: match event.error_code {
                    0 => None,
                    code => Some(error_code_from_wire(code)?),
                },
                copied: event.copied,
                history_entry_id: event.history_entry_id.map(history_id).transpose()?,
            }),
            Ok(wire::ChatStage::Failed) => ChatStageKind::Failed {
                code: error_code_from_wire(event.error_code)?,
                message: event.error_message.clone(),
                history_entry_id: event.history_entry_id.map(history_id).transpose()?,
            },
            Ok(wire::ChatStage::Unspecified) | Err(..) => {
                return Err(ProtocolError::InvalidEnum {
                    field: "stage",
                    value: event.stage,
                });
            }
        };
        Ok(Self {
            ticket: Ticket(event.ticket),
            assistant_id: decode_enum::<wire::AssistantId>(event.assistant_id, "assistant_id")?,
            kind,
        })
    }
}

impl From<AssistantId> for wire::AssistantId {
    fn from(assistant_id: AssistantId) -> Self {
        match assistant_id {
            AssistantId::ClaudeCode => Self::ClaudeCode,
            AssistantId::Codex => Self::Codex,
            AssistantId::LocalModel => Self::LocalModel,
            AssistantId::Antigravity => Self::Antigravity,
        }
    }
}

fn step_to_wire(step: Step) -> i32 {
    let code = match step {
        Step::Thinking => wire::ChatStep::Thinking,
        Step::Reading => wire::ChatStep::Reading,
        Step::Searching => wire::ChatStep::Searching,
        Step::Running => wire::ChatStep::Running,
        Step::Skill(..) => wire::ChatStep::Skill,
        Step::Unknown(code) => return code,
    };
    code as i32
}

/// A code this build does not know is kept, as `RpcErrorCode` keeps
/// its own, so a newer daemon's step still shows as one. Unspecified
/// is a daemon too old to send steps at all.
fn step_from_wire(code: i32, skill: &str) -> Result<Step, ProtocolError> {
    Ok(match wire::ChatStep::try_from(code) {
        Ok(wire::ChatStep::Thinking) => Step::Thinking,
        Ok(wire::ChatStep::Reading) => Step::Reading,
        Ok(wire::ChatStep::Searching) => Step::Searching,
        Ok(wire::ChatStep::Running) => Step::Running,
        Ok(wire::ChatStep::Skill) => Step::skill(skill),
        Ok(wire::ChatStep::Unspecified) => {
            return Err(ProtocolError::InvalidEnum {
                field: "step",
                value: code,
            });
        }
        Err(..) => Step::Unknown(code),
    })
}

impl WireEnum for wire::AssistantId {
    type Domain = AssistantId;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::ClaudeCode => Some(AssistantId::ClaudeCode),
            Self::Codex => Some(AssistantId::Codex),
            Self::LocalModel => Some(AssistantId::LocalModel),
            Self::Antigravity => Some(AssistantId::Antigravity),
            Self::Unspecified => None,
        }
    }
}

impl From<(AssistantId, Vec<String>)> for wire::ListChatSkillsResponse {
    fn from((assistant_id, names): (AssistantId, Vec<String>)) -> Self {
        Self {
            assistant_id: wire::AssistantId::from(assistant_id) as i32,
            names,
        }
    }
}

impl From<AskCall> for wire::AskRequest {
    fn from(call: AskCall) -> Self {
        use wire::ask_request::Chat;
        use wire::guided_chat::Guide;
        let path = |workdir: std::path::PathBuf| workdir.to_string_lossy().into_owned();
        let chat = match call.chat {
            ChatChoice::Folder {
                workdir,
                new_session,
            } => Chat::Folder(wire::FolderChat {
                workdir: path(workdir),
                new_session,
            }),
            ChatChoice::Named {
                name,
                workdir,
                new_session,
            } => Chat::Named(wire::NamedChat {
                name: name.as_str().to_owned(),
                workdir: workdir.map(path).unwrap_or_default(),
                new_session,
            }),
            ChatChoice::Start { workdir, quote } => Chat::Start(wire::StartChat {
                workdir: path(workdir),
                quoted_entry_id: quote.as_ref().and_then(|quote| quote.entry),
                quote: quote.map(|quote| quote.text.as_str().to_owned()),
            }),
            ChatChoice::Guided { workdir, guide } => Chat::Guided(wire::GuidedChat {
                workdir: path(workdir),
                guide: Some(match guide {
                    ChatGuide::Prompt(id) => Guide::PromptId(id.as_str().to_owned()),
                    ChatGuide::Skill(name) => Guide::Skill(name),
                }),
            }),
        };
        Self {
            assistant_id: wire::AssistantId::from(call.assistant_id) as i32,
            model_id: call.model_id.unwrap_or_default(),
            chat: Some(chat),
            text: call.text,
            own_voice: call.own_voice,
            output_mode: call
                .output_mode
                .map(|mode| wire::OutputMode::from(mode) as i32),
            tap_cancels: call.tap_cancels,
        }
    }
}

impl TryFrom<wire::AskRequest> for AskCall {
    type Error = ProtocolError;

    fn try_from(request: wire::AskRequest) -> Result<Self, Self::Error> {
        if request.text.trim().is_empty() {
            return Err(ProtocolError::EmptyPrompt);
        }
        let output_mode = request
            .output_mode
            .map(|value| decode_enum::<wire::OutputMode>(value, "output mode"))
            .transpose()?;
        let assistant_id = decode_enum::<wire::AssistantId>(request.assistant_id, "assistant_id")?;
        if !aria_settings::is_valid_model_id(&request.model_id) {
            return Err(ProtocolError::InvalidModelId);
        }
        let chat = chat_choice(request.chat.ok_or(ProtocolError::MissingBody("chat"))?)?;
        if request.own_voice && matches!(chat, ChatChoice::Guided { .. }) {
            return Err(ProtocolError::GuidedVoice);
        }
        Ok(Self {
            text: request.text,
            chat,
            assistant_id,
            model_id: Some(request.model_id).filter(|model_id| !model_id.is_empty()),
            output_mode,
            own_voice: request.own_voice,
            tap_cancels: request.tap_cancels,
        })
    }
}

/// Empty is proto3's absent. A relative path would name a folder beside the
/// daemon, not the caller. A folder's own chat goes by its path, and only an
/// absolute path keeps it apart from chat names.
fn ask_workdir(workdir: String) -> Result<Option<std::path::PathBuf>, ProtocolError> {
    if workdir.is_empty() {
        return Ok(None);
    }
    let workdir = std::path::PathBuf::from(workdir);
    if !workdir.is_absolute() {
        return Err(ProtocolError::RelativeWorkdir);
    }
    Ok(Some(workdir))
}

fn required_ask_workdir(workdir: String) -> Result<std::path::PathBuf, ProtocolError> {
    ask_workdir(workdir)?.ok_or(ProtocolError::MissingBody("assistant working directory"))
}

fn chat_choice(chat: wire::ask_request::Chat) -> Result<ChatChoice, ProtocolError> {
    use wire::ask_request::Chat;
    use wire::guided_chat::Guide;
    Ok(match chat {
        Chat::Folder(folder) => ChatChoice::Folder {
            workdir: required_ask_workdir(folder.workdir)?,
            new_session: folder.new_session,
        },
        Chat::Named(named) => ChatChoice::Named {
            name: ChatName::new(&named.name)?,
            workdir: ask_workdir(named.workdir)?,
            new_session: named.new_session,
        },
        Chat::Start(start) => ChatChoice::Start {
            workdir: required_ask_workdir(start.workdir)?,
            quote: match (start.quote, start.quoted_entry_id) {
                (Some(text), entry) => Some(Quoted {
                    text: Quote::new(text)?,
                    entry: entry.map(history_id).transpose()?,
                }),
                (None, Some(_)) => return Err(ProtocolError::MissingBody("quote")),
                (None, None) => None,
            },
        },
        Chat::Guided(guided) => ChatChoice::Guided {
            workdir: required_ask_workdir(guided.workdir)?,
            guide: match guided.guide.ok_or(ProtocolError::MissingBody("guide"))? {
                Guide::PromptId(id) => ChatGuide::Prompt(PromptId::new(id)?),
                Guide::Skill(name) if CliAssistant::is_skill_name(&name) => ChatGuide::Skill(name),
                Guide::Skill(_) => return Err(ProtocolError::InvalidSkillName),
            },
        },
    })
}

impl From<PromptCall> for wire::RunPromptRequest {
    fn from(call: PromptCall) -> Self {
        Self {
            input: Some(match call.input {
                PromptInput::Text(text) => wire::run_prompt_request::Input::Text(text),
                PromptInput::Entry(id) => wire::run_prompt_request::Input::HistoryEntryId(id),
            }),
            prompt: Some(match call.prompt {
                PromptChoice::Stored(id) => {
                    wire::run_prompt_request::Prompt::PromptId(id.as_str().to_owned())
                }
                PromptChoice::OneOff(instructions) => {
                    wire::run_prompt_request::Prompt::Instructions(instructions.as_str().to_owned())
                }
                PromptChoice::BuiltInNote => {
                    wire::run_prompt_request::Prompt::BuiltIn(wire::BuiltInPrompt::Note as i32)
                }
            }),
            application_id: call
                .application
                .map(|application| application.as_str().to_owned())
                .unwrap_or_default(),
            tap_cancels: call.tap_cancels,
            escape_cancels: call.escape_cancels,
            output_mode: call
                .output_mode
                .map(|mode| wire::OutputMode::from(mode) as i32),
        }
    }
}

impl TryFrom<wire::RunPromptRequest> for PromptCall {
    type Error = ProtocolError;

    fn try_from(request: wire::RunPromptRequest) -> Result<Self, Self::Error> {
        let input = match request.input {
            Some(wire::run_prompt_request::Input::Text(text)) if !text.trim().is_empty() => {
                PromptInput::Text(text)
            }
            Some(wire::run_prompt_request::Input::HistoryEntryId(id)) => {
                PromptInput::Entry(history_id(id)?)
            }
            Some(wire::run_prompt_request::Input::Text(_)) | None => {
                return Err(ProtocolError::EmptyPrompt);
            }
        };
        let application = Some(request.application_id)
            .filter(|id| !id.is_empty())
            .map(ApplicationId::new)
            .transpose()?;
        let output_mode = request
            .output_mode
            .map(|value| decode_enum::<wire::OutputMode>(value, "output mode"))
            .transpose()?;
        // A named app only says where to type, so it needs an output mode.
        if application.is_some() && output_mode.is_none() {
            return Err(ProtocolError::MissingBody("output mode for the named app"));
        }
        let prompt = match request.prompt {
            Some(wire::run_prompt_request::Prompt::PromptId(id)) => {
                PromptChoice::Stored(PromptId::new(id)?)
            }
            Some(wire::run_prompt_request::Prompt::Instructions(text)) => {
                PromptChoice::OneOff(Instructions::new(text)?)
            }
            Some(wire::run_prompt_request::Prompt::BuiltIn(value)) => {
                decode_enum::<wire::BuiltInPrompt>(value, "built-in prompt")?
            }
            None => return Err(ProtocolError::MissingBody("prompt")),
        };
        Ok(Self {
            input,
            prompt,
            application,
            tap_cancels: request.tap_cancels,
            escape_cancels: request.escape_cancels,
            output_mode,
        })
    }
}

impl TryFrom<wire::SavePromptRequest> for PromptDraft {
    type Error = ProtocolError;

    fn try_from(request: wire::SavePromptRequest) -> Result<Self, Self::Error> {
        if request
            .name
            .as_ref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(PromptError::Name.into());
        }
        let file = request.file.map(prompt_file).transpose()?;
        let id = request.id.map(PromptId::new).transpose()?;
        let kind = decode_enum::<wire::PromptKind>(request.kind, "prompt kind")?;
        let instructions = request.instructions.map(Instructions::new).transpose()?;
        let name = request.name;
        let expected = request.expected.map(PromptContents::try_from).transpose()?;
        let replacement = |instructions| Replacement {
            instructions,
            expected,
        };
        if let Some(id) = id {
            return Ok(Self::Edit {
                id,
                name,
                kind: Some(kind),
                file,
                instructions: instructions.map(replacement),
            });
        }
        let source = match file {
            Some(file) => NewSource::Chosen {
                file,
                name,
                instructions: instructions.map(replacement),
            },
            None => NewSource::Written {
                name: name.ok_or(ProtocolError::MissingBody(
                    "name, or a file to name it after",
                ))?,
                instructions: instructions.ok_or(ProtocolError::MissingBody("instructions"))?,
            },
        };
        Ok(Self::New { kind, source })
    }
}

impl TryFrom<wire::save_prompt_request::Expected> for PromptContents {
    type Error = ProtocolError;

    fn try_from(expected: wire::save_prompt_request::Expected) -> Result<Self, Self::Error> {
        use wire::save_prompt_request::Expected;
        match expected {
            Expected::ExpectedInstructions(text) if text.is_empty() => Ok(Self::Instructions(text)),
            Expected::ExpectedInstructions(text) => {
                Ok(Self::Instructions(Instructions::new(text)?.into_string()))
            }
            Expected::ExpectedMissing(true) => Ok(Self::Missing),
            Expected::ExpectedMissing(false) => {
                Err(ProtocolError::MissingBody("the expected contents"))
            }
        }
    }
}

fn prompt_file(file: String) -> Result<std::path::PathBuf, PromptError> {
    absolute_path(&file).ok_or(PromptError::File)
}

/// A file path a client sent. A relative path would name a file beside the
/// daemon, not the caller.
fn absolute_path(path: &str) -> Option<std::path::PathBuf> {
    let absolute = std::path::PathBuf::from(path);
    (absolute.is_absolute() && !path.contains('\0')).then_some(absolute)
}

impl TryFrom<wire::GetPromptRequest> for PromptSource {
    type Error = ProtocolError;

    fn try_from(request: wire::GetPromptRequest) -> Result<Self, Self::Error> {
        match request.source {
            Some(wire::get_prompt_request::Source::PromptId(id)) => {
                Ok(Self::Stored(PromptId::new(id)?))
            }
            Some(wire::get_prompt_request::Source::File(file)) => {
                Ok(Self::File(prompt_file(file)?))
            }
            None => Err(ProtocolError::MissingBody("prompt source")),
        }
    }
}

impl From<PromptContents> for wire::GetPromptResponse {
    fn from(contents: PromptContents) -> Self {
        let contents = match contents {
            PromptContents::Instructions(text) => {
                wire::get_prompt_response::Contents::Instructions(text)
            }
            PromptContents::Missing => wire::get_prompt_response::Contents::Missing(true),
        };
        Self {
            contents: Some(contents),
        }
    }
}

impl TryFrom<wire::RemovePromptRequest> for PromptId {
    type Error = ProtocolError;

    fn try_from(request: wire::RemovePromptRequest) -> Result<Self, Self::Error> {
        Ok(Self::new(request.id)?)
    }
}

impl From<&Prompt> for wire::RemovePromptResponse {
    fn from(prompt: &Prompt) -> Self {
        Self {
            file: prompt.file().to_string_lossy().into_owned(),
        }
    }
}

impl From<&Prompt> for wire::SavePromptResponse {
    fn from(prompt: &Prompt) -> Self {
        Self {
            id: prompt.id().as_str().to_owned(),
            file: prompt.file().to_string_lossy().into_owned(),
        }
    }
}

impl TryFrom<wire::DeliverRequest> for DeliverCall {
    type Error = ProtocolError;

    fn try_from(request: wire::DeliverRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            text: delivered_text(request.text)?,
            application: Some(request.application_id)
                .filter(|id| !id.is_empty())
                .map(ApplicationId::new)
                .transpose()?,
            output_mode: decode_enum::<wire::OutputMode>(request.output_mode, "output mode")?,
        })
    }
}

impl TryFrom<wire::RelayDeliverRequest> for PhoneText {
    type Error = ProtocolError;

    fn try_from(request: wire::RelayDeliverRequest) -> Result<Self, Self::Error> {
        let text = delivered_text(request.text)?;
        // Typed, a tab moves focus to another control, where a Return
        // would act on it. The phone picks this text, unlike a recording's.
        if text.contains('\t') {
            return Err(ProtocolError::TabInText);
        }
        Ok(Self {
            text,
            submit: request.submit,
        })
    }
}

fn delivered_text(text: String) -> Result<String, ProtocolError> {
    if text.trim().is_empty() {
        return Err(ProtocolError::EmptyText);
    }
    if text.len() > aria_platform::delivery::MAX_TEXT_BYTES {
        return Err(ProtocolError::OutOfRange("text"));
    }
    Ok(text)
}

impl From<TypedPhoneText> for wire::RelayDeliverResponse {
    fn from(typed: TypedPhoneText) -> Self {
        Self {
            delivery: wire::DeliveryOutcome::from(typed.delivery) as i32,
            submitted: typed.submitted,
            application_name: typed.application_name,
        }
    }
}

impl From<aria_platform::delivery::DeliveryOutcome> for wire::DeliverResponse {
    fn from(outcome: aria_platform::delivery::DeliveryOutcome) -> Self {
        Self {
            outcome: wire::DeliveryOutcome::from(outcome) as i32,
        }
    }
}

impl From<aria_platform::delivery::DeliveryOutcome> for wire::DeliveryOutcome {
    fn from(outcome: aria_platform::delivery::DeliveryOutcome) -> Self {
        match outcome {
            aria_platform::delivery::DeliveryOutcome::Inserted => Self::Inserted,
            aria_platform::delivery::DeliveryOutcome::Copied => Self::Copied,
        }
    }
}

impl TryFrom<wire::WriteNoteRequest> for (String, Option<AssistantId>) {
    type Error = ProtocolError;

    fn try_from(request: wire::WriteNoteRequest) -> Result<Self, Self::Error> {
        let assistant_id = request
            .assistant_id
            .map(|id| decode_enum::<wire::AssistantId>(id, "assistant_id"))
            .transpose()?;
        Ok((request.session_id, assistant_id))
    }
}

impl From<OwedNote> for wire::OwedNote {
    fn from(note: OwedNote) -> Self {
        let (ticket, assistant_id) = note.writing.unzip();
        Self {
            session_id: note.owed.session_id,
            entry_id: note.owed.entry,
            call_name: note.owed.call.unwrap_or_default(),
            ended_at: Some(wire_time(Duration::from_millis(note.owed.ended_at_ms))),
            ticket: ticket.map(|ticket| ticket.0),
            assistant_id: assistant_id.map(|id| wire::AssistantId::from(id).into()),
        }
    }
}

impl From<Vec<OwedNote>> for wire::ListOwedNotesResponse {
    fn from(notes: Vec<OwedNote>) -> Self {
        Self {
            notes: notes.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<Ticket> for wire::AskResponse {
    fn from(ticket: Ticket) -> Self {
        (ticket, None).into()
    }
}

impl From<(Ticket, Option<ChatKey>)> for wire::AskResponse {
    fn from((ticket, chat): (Ticket, Option<ChatKey>)) -> Self {
        Self {
            ticket: ticket.0,
            chat: chat.map(Into::into),
        }
    }
}

impl TryFrom<wire::AskResponse> for (Ticket, Option<ChatKey>) {
    type Error = ProtocolError;

    fn try_from(response: wire::AskResponse) -> Result<Self, Self::Error> {
        let chat = response.chat.map(TryInto::try_into).transpose()?;
        Ok((Ticket(response.ticket), chat))
    }
}

impl From<wire::AskResponse> for Ticket {
    fn from(response: wire::AskResponse) -> Self {
        Self(response.ticket)
    }
}

impl TryFrom<wire::ListPendingAsksRequest> for ChatKey {
    type Error = ProtocolError;

    fn try_from(request: wire::ListPendingAsksRequest) -> Result<Self, Self::Error> {
        required_chat(request.chat)
    }
}

impl TryFrom<wire::CancelChatRequest> for ChatKey {
    type Error = ProtocolError;

    fn try_from(request: wire::CancelChatRequest) -> Result<Self, Self::Error> {
        required_chat(request.chat)
    }
}

impl From<Vec<PendingAsk>> for wire::ListPendingAsksResponse {
    fn from(asks: Vec<PendingAsk>) -> Self {
        Self {
            asks: asks
                .into_iter()
                .map(|ask| wire::PendingAsk {
                    ticket: ask.ticket.0,
                    text: ask.text,
                    running: ask.running,
                })
                .collect(),
        }
    }
}

impl From<Ticket> for wire::CancelAskRequest {
    fn from(ticket: Ticket) -> Self {
        Self { ticket: ticket.0 }
    }
}

impl From<wire::CancelAskRequest> for Ticket {
    fn from(request: wire::CancelAskRequest) -> Self {
        Self(request.ticket)
    }
}

impl From<EnrollmentStage> for wire::Event {
    fn from(stage: EnrollmentStage) -> Self {
        Self {
            payload: Some(wire::event::Payload::Speaker(stage.into())),
        }
    }
}

impl From<EnrollmentStage> for wire::SpeakerEvent {
    fn from(stage: EnrollmentStage) -> Self {
        let counted = |code: wire::SpeakerStage, index: u32, samples: u32| Self {
            stage: code as i32,
            index,
            samples,
            error_code: 0,
        };
        match stage {
            EnrollmentStage::Recording { index, of } => {
                counted(wire::SpeakerStage::Recording, index, of)
            }
            EnrollmentStage::SampleTaken { index, of } => {
                counted(wire::SpeakerStage::SampleTaken, index, of)
            }
            EnrollmentStage::Enrolled => counted(wire::SpeakerStage::Enrolled, 0, 0),
            EnrollmentStage::Cancelled => counted(wire::SpeakerStage::Cancelled, 0, 0),
            EnrollmentStage::Failed(code) => Self {
                stage: wire::SpeakerStage::Failed as i32,
                index: 0,
                samples: 0,
                error_code: error_code_to_wire(code),
            },
        }
    }
}

impl TryFrom<&wire::SpeakerEvent> for EnrollmentStage {
    type Error = ProtocolError;

    fn try_from(event: &wire::SpeakerEvent) -> Result<Self, Self::Error> {
        match wire::SpeakerStage::try_from(event.stage) {
            Ok(wire::SpeakerStage::Recording) => Ok(Self::Recording {
                index: event.index,
                of: event.samples,
            }),
            Ok(wire::SpeakerStage::SampleTaken) => Ok(Self::SampleTaken {
                index: event.index,
                of: event.samples,
            }),
            Ok(wire::SpeakerStage::Enrolled) => Ok(Self::Enrolled),
            Ok(wire::SpeakerStage::Cancelled) => Ok(Self::Cancelled),
            Ok(wire::SpeakerStage::Failed) => {
                error_code_from_wire(event.error_code).map(Self::Failed)
            }
            Ok(wire::SpeakerStage::Unspecified) | Err(..) => Err(ProtocolError::InvalidEnum {
                field: "stage",
                value: event.stage,
            }),
        }
    }
}

impl From<Role> for wire::SpeakerRole {
    fn from(role: Role) -> Self {
        match role {
            Role::Owner => Self::Owner,
            Role::Guest => Self::Guest,
        }
    }
}

impl From<EnrollmentResult> for wire::EnrollSpeakerResponse {
    fn from(result: EnrollmentResult) -> Self {
        Self {
            role: wire::SpeakerRole::from(result.role) as i32,
            consistency: result.consistency,
        }
    }
}

/// The result of enrolling `name`; the response carries the rest.
pub(crate) fn enrollment_result(
    name: SpeakerName,
    response: wire::EnrollSpeakerResponse,
) -> Result<EnrollmentResult, ProtocolError> {
    Ok(EnrollmentResult {
        name,
        role: role(response.role)?,
        consistency: response.consistency,
    })
}

impl From<Vec<EnrolledSpeaker>> for wire::ListSpeakersResponse {
    fn from(speakers: Vec<EnrolledSpeaker>) -> Self {
        Self {
            speakers: speakers.iter().map(wire::EnrolledSpeaker::from).collect(),
        }
    }
}

impl TryFrom<wire::ListSpeakersResponse> for Vec<EnrolledSpeaker> {
    type Error = ProtocolError;

    fn try_from(response: wire::ListSpeakersResponse) -> Result<Self, Self::Error> {
        response
            .speakers
            .iter()
            .map(EnrolledSpeaker::try_from)
            .collect()
    }
}

impl From<&EnrolledSpeaker> for wire::EnrolledSpeaker {
    fn from(speaker: &EnrolledSpeaker) -> Self {
        Self {
            name: speaker.name.to_string(),
            role: wire::SpeakerRole::from(speaker.role) as i32,
            enroll_time: Some(wire_time(Duration::from_secs(speaker.enrolled_at))),
        }
    }
}

impl TryFrom<&wire::EnrolledSpeaker> for EnrolledSpeaker {
    type Error = ProtocolError;

    fn try_from(speaker: &wire::EnrolledSpeaker) -> Result<Self, Self::Error> {
        Ok(Self {
            name: speaker_name(&speaker.name)?,
            role: role(speaker.role)?,
            enrolled_at: since_epoch(speaker.enroll_time, "enroll_time")?.as_secs(),
        })
    }
}

impl From<EnrollmentRequest> for wire::EnrollSpeakerRequest {
    fn from(request: EnrollmentRequest) -> Self {
        Self {
            name: request.name.to_string(),
            role: request
                .role
                .map_or(0, |role| wire::SpeakerRole::from(role) as i32),
            samples: request.samples,
            replace: request.replace,
        }
    }
}

impl TryFrom<wire::EnrollSpeakerRequest> for EnrollmentRequest {
    type Error = ProtocolError;

    fn try_from(request: wire::EnrollSpeakerRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            name: speaker_name(&request.name)?,
            role: decode_role(request.role)?,
            samples: request.samples,
            replace: request.replace,
        })
    }
}

/// The role a daemon answered with. Unspecified is a request, never an
/// answer.
pub(crate) fn role(role: i32) -> Result<Role, ProtocolError> {
    decode_role(role)?.ok_or(ProtocolError::InvalidEnum {
        field: "role",
        value: role,
    })
}

/// `None` for the unspecified role, which is how a client says "whichever
/// role fits".
fn decode_role(role: i32) -> Result<Option<Role>, ProtocolError> {
    match wire::SpeakerRole::try_from(role) {
        Ok(wire::SpeakerRole::Unspecified) => Ok(None),
        Ok(wire::SpeakerRole::Owner) => Ok(Some(Role::Owner)),
        Ok(wire::SpeakerRole::Guest) => Ok(Some(Role::Guest)),
        Err(_unknown) => Err(ProtocolError::InvalidEnum {
            field: "role",
            value: role,
        }),
    }
}

pub(crate) fn speaker_name(name: &str) -> Result<SpeakerName, ProtocolError> {
    SpeakerName::new(name).map_err(|source| ProtocolError::SpeakerName { source })
}

fn wire_speaker_name(name: Option<SpeakerName>) -> String {
    name.map(|name| name.as_str().to_owned())
        .unwrap_or_default()
}

fn optional_speaker_name(name: &str) -> Result<Option<SpeakerName>, ProtocolError> {
    match name {
        "" => Ok(None),
        name => speaker_name(name).map(Some),
    }
}

impl From<SystemTranscriptionStarted> for wire::StartSystemTranscriptionResponse {
    fn from(started: SystemTranscriptionStarted) -> Self {
        Self {
            already_running: started.already_running,
            transcript_path: started.transcript.display().to_string(),
            saving: wire::TranscriptSaving::from(started.saving) as i32,
            speaker_model_missing: speaker_model_missing(started.speaker_model),
            text_only_reason: text_only_to_wire(started.text_only),
            session_id: started.session_id.to_string(),
        }
    }
}

fn text_only_to_wire(text_only: Option<TextOnly>) -> i32 {
    let reason = match text_only {
        None => wire::TextOnlyReason::Unspecified,
        Some(TextOnly::NotExplained) => wire::TextOnlyReason::NotExplained,
        Some(TextOnly::StorageUnavailable) => wire::TextOnlyReason::StorageUnavailable,
    };
    reason as i32
}

fn text_only_from_wire(value: i32) -> Option<TextOnly> {
    match wire::TextOnlyReason::try_from(value) {
        Ok(wire::TextOnlyReason::NotExplained) => Some(TextOnly::NotExplained),
        Ok(wire::TextOnlyReason::StorageUnavailable) => Some(TextOnly::StorageUnavailable),
        Ok(wire::TextOnlyReason::Unspecified) | Err(_) => None,
    }
}

fn speaker_model_missing(model: SpeakerModel) -> bool {
    model == SpeakerModel::Missing
}

fn speaker_model(missing: bool) -> SpeakerModel {
    if missing {
        SpeakerModel::Missing
    } else {
        SpeakerModel::Installed
    }
}

impl TryFrom<wire::StartSystemTranscriptionResponse> for SystemTranscriptionStarted {
    type Error = ProtocolError;

    fn try_from(response: wire::StartSystemTranscriptionResponse) -> Result<Self, Self::Error> {
        let saving = match wire::TranscriptSaving::try_from(response.saving) {
            Ok(wire::TranscriptSaving::History) => TranscriptSaving::History,
            Ok(wire::TranscriptSaving::HistoryOff) => TranscriptSaving::HistoryOff,
            Ok(wire::TranscriptSaving::HistoryFull) => TranscriptSaving::HistoryFull,
            Ok(wire::TranscriptSaving::Output) => TranscriptSaving::Output,
            Ok(wire::TranscriptSaving::Unspecified) | Err(_) => {
                return Err(ProtocolError::InvalidEnum {
                    field: "transcript saving",
                    value: response.saving,
                });
            }
        };
        Ok(Self {
            already_running: response.already_running,
            transcript: response.transcript_path.into(),
            saving,
            speaker_model: speaker_model(response.speaker_model_missing),
            text_only: text_only_from_wire(response.text_only_reason),
            session_id: Arc::from(response.session_id),
        })
    }
}

impl From<TranscriptSaving> for wire::TranscriptSaving {
    fn from(saving: TranscriptSaving) -> Self {
        match saving {
            TranscriptSaving::History => Self::History,
            TranscriptSaving::HistoryOff => Self::HistoryOff,
            TranscriptSaving::HistoryFull => Self::HistoryFull,
            TranscriptSaving::Output => Self::Output,
        }
    }
}

impl From<SystemTranscriptionStopped> for wire::StopSystemTranscriptionResponse {
    fn from(stopped: SystemTranscriptionStopped) -> Self {
        Self {
            was_running: stopped.was_running,
            transcript_path: stopped.transcript.display().to_string(),
        }
    }
}

impl From<wire::StopSystemTranscriptionResponse> for SystemTranscriptionStopped {
    fn from(response: wire::StopSystemTranscriptionResponse) -> Self {
        Self {
            was_running: response.was_running,
            transcript: response.transcript_path.into(),
        }
    }
}

impl From<SystemTranscriptionSnapshot> for wire::GetSystemTranscriptionStatusResponse {
    fn from(snapshot: SystemTranscriptionSnapshot) -> Self {
        let error_code = match &snapshot.ended {
            Some(Ended::Failed(failure)) => error_code_to_wire(failure.code),
            Some(Ended::Stopped(_)) | None => wire::ErrorCode::Unspecified as i32,
        };
        Self {
            running: snapshot.running,
            transcript_path: snapshot.transcript.display().to_string(),
            speaker_model_missing: speaker_model_missing(snapshot.speaker_model),
            ending: snapshot.ended.map(|ended| match ended {
                Ended::Stopped(reason) => {
                    StatusEnding::StopReason(stop_reason_to_wire(reason) as i32)
                }
                Ended::Failed(failure) => StatusEnding::ErrorMessage(failure.to_string()),
            }),
            error_code,
            explanation_needed: snapshot.explanation_needed,
            audio_saving: match snapshot.audio_saving {
                None => wire::AudioSaving::Unspecified,
                Some(AudioSaving::OnTime) => wire::AudioSaving::OnTime,
                Some(AudioSaving::Late) => wire::AudioSaving::Late,
                Some(AudioSaving::Incomplete) => wire::AudioSaving::Incomplete,
            } as i32,
            text_only_reason: text_only_to_wire(snapshot.text_only),
            unsupported_language: snapshot.unsupported_language.unwrap_or_default(),
            low_disk_space: snapshot.is_low_on_space,
            flow: snapshot.flow.map(wire::SessionFlow::from),
            call_alert: snapshot.call_alert.map(wire::CallAlert::from),
        }
    }
}

impl From<wire::GetSystemTranscriptionStatusResponse> for SystemTranscriptionSnapshot {
    fn from(response: wire::GetSystemTranscriptionStatusResponse) -> Self {
        let code = error_code_from_wire(response.error_code)
            .unwrap_or(RpcErrorCode::Unknown(response.error_code));
        Self {
            running: response.running,
            transcript: response.transcript_path.into(),
            speaker_model: speaker_model(response.speaker_model_missing),
            ended: response.ending.and_then(|ending| match ending {
                StatusEnding::StopReason(reason) => {
                    stop_reason_from_wire(reason).map(Ended::Stopped)
                }
                StatusEnding::ErrorMessage(message) => {
                    Some(Ended::Failed(RpcFailure::new(code, message)))
                }
            }),
            explanation_needed: response.explanation_needed,
            audio_saving: match wire::AudioSaving::try_from(response.audio_saving) {
                Ok(wire::AudioSaving::OnTime) => Some(AudioSaving::OnTime),
                Ok(wire::AudioSaving::Late) => Some(AudioSaving::Late),
                Ok(wire::AudioSaving::Incomplete) => Some(AudioSaving::Incomplete),
                Ok(wire::AudioSaving::Unspecified) | Err(_) => None,
            },
            text_only: text_only_from_wire(response.text_only_reason),
            unsupported_language: Some(response.unsupported_language)
                .filter(|language| !language.is_empty()),
            is_low_on_space: response.low_disk_space,
            flow: response.flow.map(FlowSnapshot::from),
            call_alert: response.call_alert.map(CallAlert::from),
        }
    }
}

impl From<FlowSnapshot> for wire::SessionFlow {
    fn from(flow: FlowSnapshot) -> Self {
        Self {
            session_id: flow.session_id.to_string(),
            app_name: shown(flow.app),
            call_name: flow.call.map(|name| name.to_string()),
            paused: flow.is_paused,
            ended: flow.has_ended,
            microphone_recorded: flow.has_microphone_audio,
            apps_unreadable: flow.is_blind,
            mac_audio_failing: flow.is_mac_audio_failing,
            microphone: match flow.microphone {
                MicrophoneState::Unavailable => wire::SessionMicrophone::Unspecified,
                MicrophoneState::Off => wire::SessionMicrophone::Off,
                MicrophoneState::Waiting => wire::SessionMicrophone::Waiting,
                MicrophoneState::On => wire::SessionMicrophone::On,
                MicrophoneState::Failing => wire::SessionMicrophone::Failing,
            } as i32,
            question: flow.question.map(|question| wire::SessionQuestion {
                id: question.id,
                kind: match question.kind {
                    QuestionKind::CallOver => wire::SessionQuestionKind::CallOver,
                    QuestionKind::AnotherCall => wire::SessionQuestionKind::AnotherCall,
                    QuestionKind::Slept => wire::SessionQuestionKind::Slept,
                } as i32,
                call_name: shown(question.call),
                can_continue: question.can_continue,
            }),
        }
    }
}

impl From<wire::SessionFlow> for FlowSnapshot {
    fn from(flow: wire::SessionFlow) -> Self {
        Self {
            session_id: Arc::from(flow.session_id),
            app: named(flow.app_name),
            call: flow.call_name.map(Arc::from),
            microphone: match wire::SessionMicrophone::try_from(flow.microphone) {
                Ok(wire::SessionMicrophone::Off) => MicrophoneState::Off,
                Ok(wire::SessionMicrophone::Waiting) => MicrophoneState::Waiting,
                Ok(wire::SessionMicrophone::On) => MicrophoneState::On,
                Ok(wire::SessionMicrophone::Failing) => MicrophoneState::Failing,
                Ok(wire::SessionMicrophone::Unspecified) | Err(_) => MicrophoneState::Unavailable,
            },
            is_paused: flow.paused,
            has_ended: flow.ended,
            has_microphone_audio: flow.microphone_recorded,
            is_blind: flow.apps_unreadable,
            is_mac_audio_failing: flow.mac_audio_failing,
            question: flow.question.and_then(|question| {
                let kind = match wire::SessionQuestionKind::try_from(question.kind) {
                    Ok(wire::SessionQuestionKind::CallOver) => QuestionKind::CallOver,
                    Ok(wire::SessionQuestionKind::AnotherCall) => QuestionKind::AnotherCall,
                    Ok(wire::SessionQuestionKind::Slept) => QuestionKind::Slept,
                    // This build can't put it to anyone.
                    Ok(wire::SessionQuestionKind::Unspecified) | Err(_) => return None,
                };
                Some(Question {
                    id: question.id,
                    kind,
                    call: named(question.call_name),
                    can_continue: question.can_continue,
                })
            }),
        }
    }
}

impl From<CallAlert> for wire::CallAlert {
    fn from(alert: CallAlert) -> Self {
        let call_name = alert.call_name().to_owned();
        let CallAlert { id, app, .. } = alert;
        Self {
            id,
            call_name,
            app_name: app.name,
            application_id: ApplicationId::new(app.id)
                .map(|id| id.as_str().to_owned())
                .unwrap_or_default(),
        }
    }
}

impl From<wire::CallAlert> for CallAlert {
    fn from(alert: wire::CallAlert) -> Self {
        let site = Some(alert.call_name).filter(|name| !name.is_empty() && *name != alert.app_name);
        Self {
            id: alert.id,
            site: site.map(Arc::from),
            app: App {
                id: alert.application_id,
                name: alert.app_name,
            },
        }
    }
}

fn shown(name: Option<Arc<str>>) -> String {
    name.map(|name| name.to_string()).unwrap_or_default()
}

fn named(name: String) -> Option<Arc<str>> {
    (!name.is_empty()).then(|| Arc::from(name))
}

impl TryFrom<wire::AnswerSessionRequest> for (String, u32, Answer) {
    type Error = ProtocolError;

    fn try_from(request: wire::AnswerSessionRequest) -> Result<Self, Self::Error> {
        let answer = match wire::SessionAnswer::try_from(request.answer) {
            Ok(wire::SessionAnswer::Continue) => Answer::Continue,
            Ok(wire::SessionAnswer::StartNew) => Answer::StartNew,
            Ok(wire::SessionAnswer::End) => Answer::End,
            Ok(wire::SessionAnswer::Unspecified) | Err(_) => {
                return Err(ProtocolError::InvalidEnum {
                    field: "answer",
                    value: request.answer,
                });
            }
        };
        Ok((request.session_id, request.question_id, answer))
    }
}

impl From<Answer> for wire::SessionAnswer {
    fn from(answer: Answer) -> Self {
        match answer {
            Answer::Continue => Self::Continue,
            Answer::StartNew => Self::StartNew,
            Answer::End => Self::End,
        }
    }
}

fn stop_reason_to_wire(reason: StopReason) -> wire::SystemTranscriptionStopReason {
    match reason {
        StopReason::Asked => wire::SystemTranscriptionStopReason::Asked,
        StopReason::AutoStop => wire::SystemTranscriptionStopReason::AutoStop,
        StopReason::CallEnded => wire::SystemTranscriptionStopReason::CallEnded,
        StopReason::Unanswered => wire::SystemTranscriptionStopReason::Unanswered,
    }
}

fn kept_to_wire(transcript: Option<Arc<std::path::Path>>) -> String {
    transcript.map_or_else(String::new, |path| path.display().to_string())
}

fn kept_from_wire(path: &str) -> Option<Arc<std::path::Path>> {
    (!path.is_empty()).then(|| Arc::from(std::path::Path::new(path)))
}

fn stop_reason_from_wire(value: i32) -> Option<StopReason> {
    match wire::SystemTranscriptionStopReason::try_from(value) {
        Ok(wire::SystemTranscriptionStopReason::Asked) => Some(StopReason::Asked),
        Ok(wire::SystemTranscriptionStopReason::AutoStop) => Some(StopReason::AutoStop),
        Ok(wire::SystemTranscriptionStopReason::CallEnded) => Some(StopReason::CallEnded),
        Ok(wire::SystemTranscriptionStopReason::Unanswered) => Some(StopReason::Unanswered),
        Ok(wire::SystemTranscriptionStopReason::Unspecified) | Err(_) => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Follows {
    Everything,
    Calls,
    /// The call with this alert ID.
    AlertedCall(u32),
}

pub(crate) struct SystemTranscriptionStart {
    pub(crate) output: Option<std::path::PathBuf>,
    pub(crate) notice: RecordingNotice,
    pub(crate) follows: Follows,
}

impl TryFrom<wire::StartSystemTranscriptionRequest> for SystemTranscriptionStart {
    type Error = ProtocolError;

    fn try_from(request: wire::StartSystemTranscriptionRequest) -> Result<Self, Self::Error> {
        let output = request
            .transcript_path
            .map(|path| absolute_path(&path).ok_or(ProtocolError::InvalidTranscriptPath))
            .transpose()?;
        Ok(Self {
            output,
            notice: match request.explained_version {
                Some(version) => RecordingNotice::Explained(version),
                None if request.shows_recording => RecordingNotice::OnScreen,
                None if request.person_started => RecordingNotice::SeenBefore,
                None => RecordingNotice::Missing,
            },
            follows: match (request.follows_calls, request.call_alert) {
                (true, Some(id)) => Follows::AlertedCall(id),
                (true, None) => Follows::Calls,
                (false, None) => Follows::Everything,
                (false, Some(_)) => return Err(ProtocolError::AlertWithoutCalls),
            },
        })
    }
}

/// More sessions than anyone has waiting. Each one costs a write.
const MAX_SEEN_DEADLINES: usize = 1_000;

pub(crate) struct UnsavedQuery {
    pub(crate) shows_sessions: bool,
    pub(crate) seen_deadlines: Vec<String>,
    pub(crate) text: String,
}

impl TryFrom<wire::ListUnsavedTranscriptsRequest> for UnsavedQuery {
    type Error = ProtocolError;

    fn try_from(request: wire::ListUnsavedTranscriptsRequest) -> Result<Self, Self::Error> {
        if request.query.len() > aria_voice::history::HistoryQuery::MAX_QUERY_BYTES {
            return Err(ProtocolError::OutOfRange("query"));
        }
        if request.seen_deadlines.len() > MAX_SEEN_DEADLINES {
            return Err(ProtocolError::OutOfRange("seen_deadlines"));
        }
        Ok(Self {
            shows_sessions: request.shows_sessions,
            seen_deadlines: request.seen_deadlines,
            text: request.query,
        })
    }
}

pub(crate) struct MicrophoneChange {
    pub(crate) session_id: String,
    /// `None` leaves the microphone as it is.
    pub(crate) is_wanted: Option<bool>,
    pub(crate) deletes: bool,
}

impl TryFrom<wire::SetSessionMicrophoneRequest> for MicrophoneChange {
    type Error = ProtocolError;

    fn try_from(request: wire::SetSessionMicrophoneRequest) -> Result<Self, Self::Error> {
        if request.on.is_none() && !request.delete_recorded {
            return Err(ProtocolError::MissingBody("microphone change"));
        }
        Ok(Self {
            session_id: request.session_id,
            is_wanted: request.on,
            deletes: request.delete_recorded,
        })
    }
}

/// The unsaved transcript's name, and where its copy goes.
impl TryFrom<wire::ExportUnsavedTranscriptRequest> for (String, std::path::PathBuf) {
    type Error = ProtocolError;

    fn try_from(request: wire::ExportUnsavedTranscriptRequest) -> Result<Self, Self::Error> {
        let destination =
            absolute_path(&request.destination).ok_or(ProtocolError::InvalidTranscriptPath)?;
        Ok((request.name, destination))
    }
}

/// The unsaved transcript's name, and the text the client copied.
impl TryFrom<wire::DiscardUnsavedTranscriptRequest> for (String, Option<CopiedText>) {
    type Error = ProtocolError;

    fn try_from(request: wire::DiscardUnsavedTranscriptRequest) -> Result<Self, Self::Error> {
        let copied = request
            .copied_sha256
            .map(|sha256| <[u8; 32]>::try_from(sha256.as_slice()))
            .transpose()
            .map_err(|_| ProtocolError::InvalidCopiedText)?;
        Ok((request.name, copied.map(CopiedText)))
    }
}

impl From<UnsavedText> for wire::ReadUnsavedTranscriptResponse {
    fn from(unsaved: UnsavedText) -> Self {
        Self {
            text: unsaved.text,
            read: wire::HistoryTranscriptRead::from(unsaved.read) as i32,
        }
    }
}

impl From<SavedSession> for wire::SavedSession {
    fn from(session: SavedSession) -> Self {
        Self {
            id: session.id,
            started_at: Some(wire_time(Duration::from_millis(session.started_at_ms))),
            duration: Some(wire_duration(Duration::from_millis(session.duration_ms))),
            state: match session.state {
                SavedState::Interrupted => wire::SavedSessionState::Interrupted,
                SavedState::Finishing => wire::SavedSessionState::Finishing,
                SavedState::Missing => wire::SavedSessionState::Missing,
                SavedState::PassFailed => wire::SavedSessionState::PassFailed,
            } as i32,
            audio_deadline: session
                .audio_due_at_ms
                .map(|due| wire_time(Duration::from_millis(due))),
            finish_failed: session.finish_failed,
            entry_id: session.entry,
        }
    }
}

impl From<UnsavedListing> for wire::ListUnsavedTranscriptsResponse {
    fn from(listing: UnsavedListing) -> Self {
        let UnsavedListing {
            unsaved,
            sessions,
            editable,
            said,
        } = listing;
        Self {
            transcripts: unsaved
                .transcripts
                .into_iter()
                .map(|transcript| wire::UnsavedTranscript {
                    name: transcript.name().to_owned(),
                    started_at: Some(wire_time(Duration::from_millis(transcript.started_at_ms()))),
                    duration: Some(wire_duration(Duration::from_millis(
                        transcript.duration_ms(),
                    ))),
                    has_query: said.contains(transcript.path()),
                    session_id: transcript
                        .name()
                        .strip_suffix(".txt")
                        .filter(|name| editable.contains(*name))
                        .map(str::to_owned),
                })
                .collect(),
            history_full: unsaved.history_full,
            unsaved_dir: unsaved.unsaved_dir.display().to_string(),
            sessions_unavailable: sessions.is_none(),
            sessions: sessions
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect(),
        }
    }
}

impl From<&SessionTranscript> for wire::Transcript {
    fn from(transcript: &SessionTranscript) -> Self {
        Self {
            session_id: transcript.session_id.clone(),
            started_at: Some(wire_time(Duration::from_millis(transcript.started_at_ms))),
            duration: Some(wire_duration(Duration::from_millis(transcript.duration_ms))),
            lines: transcript
                .document
                .lines()
                .iter()
                .map(|line| wire::SessionLine {
                    id: line.id,
                    start: Some(wire_duration(line.from)),
                    text: line.text.clone(),
                    speaker_id: line.speaker,
                    repeat: line.is_repeat,
                })
                .collect(),
            speakers: transcript
                .document
                .speakers()
                .iter()
                .map(|speaker| wire::SessionSpeaker {
                    id: speaker.id,
                    name: speaker.name().to_owned(),
                    heard_label: speaker.label.clone(),
                    name_source: match speaker.source() {
                        NameSource::Number => wire::SpeakerNameSource::Number,
                        NameSource::Person => wire::SpeakerNameSource::Person,
                        NameSource::VoiceProfile => wire::SpeakerNameSource::VoiceProfile,
                    } as i32,
                })
                .collect(),
            file_changed: transcript.is_changed_outside,
            final_pass: Some(transcript.final_pass.into()),
        }
    }
}

impl From<&SessionTranscript> for wire::GetTranscriptResponse {
    fn from(transcript: &SessionTranscript) -> Self {
        Self {
            transcript: Some(transcript.into()),
        }
    }
}

impl From<&SessionTranscript> for wire::RenameSpeakerResponse {
    fn from(transcript: &SessionTranscript) -> Self {
        Self {
            transcript: Some(transcript.into()),
        }
    }
}

impl From<FinalPass> for wire::FinalPass {
    fn from(pass: FinalPass) -> Self {
        let state = match pass {
            FinalPass::Done => wire::FinalPassState::Done,
            FinalPass::Waiting => wire::FinalPassState::Waiting,
            FinalPass::Running => wire::FinalPassState::Running,
            FinalPass::Failed => wire::FinalPassState::Failed,
        };
        Self {
            state: state as i32,
        }
    }
}

impl From<Option<CallAlert>> for wire::Event {
    fn from(alert: Option<CallAlert>) -> Self {
        Self {
            payload: Some(wire::event::Payload::CallAlert(wire::CallAlertChanged {
                alert: alert.map(wire::CallAlert::from),
            })),
        }
    }
}

impl From<SideLevel> for wire::Event {
    fn from(SideLevel { side, level }: SideLevel) -> Self {
        Self {
            payload: Some(match side {
                Side::Theirs => {
                    wire::event::Payload::SystemAudioLevel(wire::SystemAudioLevel { level })
                }
                Side::Yours => {
                    wire::event::Payload::SessionMicrophoneLevel(wire::SessionMicrophoneLevel {
                        level,
                    })
                }
            }),
        }
    }
}

impl From<SessionStage> for wire::Event {
    fn from(stage: SessionStage) -> Self {
        Self {
            payload: Some(wire::event::Payload::SystemTranscription(stage.into())),
        }
    }
}

impl From<SessionEvent> for wire::Event {
    fn from(event: SessionEvent) -> Self {
        match event {
            SessionEvent::Stage(stage) => stage.into(),
            SessionEvent::Level(level) => level.into(),
            SessionEvent::CallAlert(alert) => alert.into(),
            SessionEvent::TranscriptChanged(session) => Self {
                payload: Some(wire::event::Payload::SessionTranscript(
                    wire::SessionTranscriptChanged {
                        session_id: session.as_deref().unwrap_or_default().to_owned(),
                    },
                )),
            },
        }
    }
}

impl From<SessionStage> for wire::SystemTranscriptionEvent {
    fn from(SessionStage { session_id, stage }: SessionStage) -> Self {
        Self {
            session_id: session_id.to_string(),
            ..stage.into()
        }
    }
}

impl TryFrom<&wire::SystemTranscriptionEvent> for SessionStage {
    type Error = ProtocolError;

    fn try_from(event: &wire::SystemTranscriptionEvent) -> Result<Self, Self::Error> {
        Ok(Self {
            session_id: Arc::from(event.session_id.as_str()),
            stage: event.try_into()?,
        })
    }
}

fn paragraph_join_to_wire(join: Option<ParagraphJoin>) -> i32 {
    let join = match join {
        None => wire::ParagraphJoin::Unspecified,
        Some(ParagraphJoin::Starts) => wire::ParagraphJoin::Starts,
        Some(ParagraphJoin::Continues) => wire::ParagraphJoin::Continues,
        Some(ParagraphJoin::TakesBackClosingMark) => wire::ParagraphJoin::TakesBackClosingMark,
    };
    join as i32
}

fn paragraph_join(join: i32) -> Option<ParagraphJoin> {
    match wire::ParagraphJoin::try_from(join) {
        Ok(wire::ParagraphJoin::Starts) => Some(ParagraphJoin::Starts),
        Ok(wire::ParagraphJoin::Continues) => Some(ParagraphJoin::Continues),
        Ok(wire::ParagraphJoin::TakesBackClosingMark) => Some(ParagraphJoin::TakesBackClosingMark),
        Ok(wire::ParagraphJoin::Unspecified) | Err(_) => None,
    }
}

impl From<SystemTranscriptionStage> for wire::SystemTranscriptionEvent {
    fn from(stage: SystemTranscriptionStage) -> Self {
        match stage {
            SystemTranscriptionStage::Started {
                transcript,
                speaker_model,
            } => Self {
                stage: wire::SystemTranscriptionStage::Started as i32,
                transcript_path: transcript.display().to_string(),
                speaker_model_missing: speaker_model_missing(speaker_model),
                ..Self::default()
            },
            SystemTranscriptionStage::SegmentTranscribed {
                text,
                speaker,
                at_seconds,
                paragraph_join,
                line,
            } => Self {
                stage: wire::SystemTranscriptionStage::SegmentTranscribed as i32,
                text: text.to_string(),
                speaker_label: speaker
                    .label()
                    .map(|label| label.to_string())
                    .unwrap_or_default(),
                offset: Some(wire_duration(Duration::from_secs(at_seconds))),
                paragraph_join: paragraph_join_to_wire(paragraph_join),
                line: line.map(|line| line.number),
                line_join: paragraph_join_to_wire(line.map(|line| line.join)),
                tentative_speaker: matches!(speaker, SegmentSpeaker::Tentative(_)),
                ..Self::default()
            },
            SystemTranscriptionStage::LinesRevised { from, lines } => Self {
                stage: wire::SystemTranscriptionStage::LinesRevised as i32,
                revised_from: from,
                revised_lines: lines.into_iter().map(wire::TranscriptLine::from).collect(),
                ..Self::default()
            },
            SystemTranscriptionStage::SpeakerMerged { from, into } => Self {
                stage: wire::SystemTranscriptionStage::SpeakerMerged as i32,
                speaker_label: into.to_string(),
                merged_from_label: from.to_string(),
                ..Self::default()
            },
            SystemTranscriptionStage::FlowChanged(flow) => Self {
                stage: wire::SystemTranscriptionStage::FlowChanged as i32,
                flow: Some(flow.into()),
                ..Self::default()
            },
            SystemTranscriptionStage::Stopped {
                reason,
                transcript,
                entry,
                note_pending,
                transcript_empty,
            } => Self {
                stage: wire::SystemTranscriptionStage::Stopped as i32,
                entry_id: entry,
                note_pending,
                transcript_empty,
                stop_reason: stop_reason_to_wire(reason) as i32,
                transcript_path: kept_to_wire(transcript),
                ..Self::default()
            },
            SystemTranscriptionStage::Failed {
                code,
                transcript,
                entry,
            } => Self {
                stage: wire::SystemTranscriptionStage::Failed as i32,
                entry_id: entry,
                error_code: error_code_to_wire(code),
                transcript_path: kept_to_wire(transcript),
                ..Self::default()
            },
        }
    }
}

impl From<TranscriptLine> for wire::TranscriptLine {
    fn from(line: TranscriptLine) -> Self {
        Self {
            offset: Some(wire_duration(Duration::from_secs(line.at_seconds))),
            speaker_label: line
                .label
                .map(|label| label.to_string())
                .unwrap_or_default(),
            text: line.text.to_string(),
        }
    }
}

impl TryFrom<&wire::TranscriptLine> for TranscriptLine {
    type Error = ProtocolError;

    fn try_from(line: &wire::TranscriptLine) -> Result<Self, Self::Error> {
        Ok(Self {
            at_seconds: duration(
                line.offset.ok_or(ProtocolError::MissingBody("offset"))?,
                "offset",
            )?
            .as_secs(),
            label: (!line.speaker_label.is_empty()).then(|| Arc::from(line.speaker_label.as_str())),
            text: Arc::from(line.text.as_str()),
        })
    }
}

impl TryFrom<&wire::SystemTranscriptionEvent> for SystemTranscriptionStage {
    type Error = ProtocolError;

    fn try_from(event: &wire::SystemTranscriptionEvent) -> Result<Self, Self::Error> {
        match wire::SystemTranscriptionStage::try_from(event.stage) {
            Ok(wire::SystemTranscriptionStage::Started) => Ok(Self::Started {
                transcript: Arc::from(std::path::Path::new(&event.transcript_path)),
                speaker_model: speaker_model(event.speaker_model_missing),
            }),
            Ok(wire::SystemTranscriptionStage::SegmentTranscribed) => {
                let label = (!event.speaker_label.is_empty())
                    .then(|| Arc::from(event.speaker_label.as_str()));
                Ok(Self::SegmentTranscribed {
                    text: Arc::from(event.text.as_str()),
                    speaker: if event.tentative_speaker {
                        SegmentSpeaker::Tentative(label)
                    } else {
                        SegmentSpeaker::Set(label)
                    },
                    at_seconds: duration(
                        event.offset.ok_or(ProtocolError::MissingBody("offset"))?,
                        "offset",
                    )?
                    .as_secs(),
                    paragraph_join: paragraph_join(event.paragraph_join),
                    line: match (event.line, paragraph_join(event.line_join)) {
                        (Some(number), Some(join)) => Some(LinePlacement { number, join }),
                        (Some(_), None) => return Err(ProtocolError::MissingBody("line_join")),
                        (None, _) => None,
                    },
                })
            }
            Ok(wire::SystemTranscriptionStage::LinesRevised) => Ok(Self::LinesRevised {
                from: event.revised_from,
                lines: event
                    .revised_lines
                    .iter()
                    .map(TranscriptLine::try_from)
                    .collect::<Result<_, _>>()?,
            }),
            Ok(wire::SystemTranscriptionStage::SpeakerMerged) => Ok(Self::SpeakerMerged {
                from: Arc::from(event.merged_from_label.as_str()),
                into: Arc::from(event.speaker_label.as_str()),
            }),
            Ok(wire::SystemTranscriptionStage::FlowChanged) => event
                .flow
                .clone()
                .map(|flow| Self::FlowChanged(flow.into()))
                .ok_or(ProtocolError::MissingBody("flow")),
            Ok(wire::SystemTranscriptionStage::Stopped) => Ok(Self::Stopped {
                reason: stop_reason_from_wire(event.stop_reason).unwrap_or(StopReason::Asked),
                transcript: kept_from_wire(&event.transcript_path),
                entry: event.entry_id,
                note_pending: event.note_pending,
                transcript_empty: event.transcript_empty,
            }),
            Ok(wire::SystemTranscriptionStage::Failed) => error_code_from_wire(event.error_code)
                .map(|code| Self::Failed {
                    code,
                    transcript: kept_from_wire(&event.transcript_path),
                    entry: event.entry_id,
                }),
            Ok(wire::SystemTranscriptionStage::Unspecified) | Err(..) => {
                Err(ProtocolError::InvalidEnum {
                    field: "stage",
                    value: event.stage,
                })
            }
        }
    }
}

impl From<SpeechStage> for wire::SpeechEvent {
    fn from(stage: SpeechStage) -> Self {
        let (code, error) = match stage {
            SpeechStage::Synthesizing => (wire::SpeechStage::Synthesizing, 0),
            SpeechStage::Speaking => (wire::SpeechStage::Speaking, 0),
            SpeechStage::Spoken => (wire::SpeechStage::Completed, 0),
            SpeechStage::Stopped => (wire::SpeechStage::Interrupted, 0),
            SpeechStage::Cancelled => (wire::SpeechStage::Cancelled, 0),
            SpeechStage::Failed(code) => (wire::SpeechStage::Failed, error_code_to_wire(code)),
        };
        Self {
            stage: code as i32,
            error_code: error,
        }
    }
}

impl TryFrom<&wire::SpeechEvent> for SpeechStage {
    type Error = ProtocolError;

    fn try_from(event: &wire::SpeechEvent) -> Result<Self, Self::Error> {
        match wire::SpeechStage::try_from(event.stage) {
            Ok(wire::SpeechStage::Synthesizing) => Ok(Self::Synthesizing),
            Ok(wire::SpeechStage::Speaking) => Ok(Self::Speaking),
            Ok(wire::SpeechStage::Completed) => Ok(Self::Spoken),
            Ok(wire::SpeechStage::Interrupted) => Ok(Self::Stopped),
            Ok(wire::SpeechStage::Cancelled) => Ok(Self::Cancelled),
            // 0 is rejected rather than kept as Unknown(0): unknown codes
            // must round-trip, but UNSPECIFIED must never re-enter the wire.
            Ok(wire::SpeechStage::Failed) => match error_code_from_wire(event.error_code) {
                Ok(code) => Ok(Self::Failed(code)),
                Err(error) => Err(error),
            },
            Ok(wire::SpeechStage::Unspecified) | Err(..) => Err(ProtocolError::InvalidEnum {
                field: "stage",
                value: event.stage,
            }),
        }
    }
}

impl From<SpeechRequest> for wire::SpeakRequest {
    fn from(request: SpeechRequest) -> Self {
        Self {
            text: request.text.as_str().to_owned(),
            voice: request.voice.map(|voice| voice.as_str().to_owned()),
            rate: request.rate.map(|rate| rate.get()),
        }
    }
}

impl TryFrom<wire::SpeakRequest> for SpeechRequest {
    type Error = ProtocolError;

    fn try_from(request: wire::SpeakRequest) -> Result<Self, Self::Error> {
        let rate = request
            .rate
            .map(|rate| SpeakingRate::new(rate).map_err(ProtocolError::InvalidSpeakingRate))
            .transpose()?;
        Ok(Self {
            text: SpeechText::new(request.text)?,
            voice: request.voice.map(Voice::new).transpose()?,
            rate,
        })
    }
}

impl From<SpeechOutcome> for wire::SpeakResponse {
    fn from(outcome: SpeechOutcome) -> Self {
        Self {
            outcome: match outcome {
                SpeechOutcome::Spoken => wire::SpeechOutcome::Completed,
                SpeechOutcome::Stopped => wire::SpeechOutcome::Interrupted,
            } as i32,
        }
    }
}

impl TryFrom<wire::SpeakResponse> for SpeechOutcome {
    type Error = ProtocolError;

    fn try_from(response: wire::SpeakResponse) -> Result<Self, Self::Error> {
        match wire::SpeechOutcome::try_from(response.outcome) {
            Ok(wire::SpeechOutcome::Completed) => Ok(Self::Spoken),
            Ok(wire::SpeechOutcome::Interrupted) => Ok(Self::Stopped),
            _ => Err(ProtocolError::InvalidEnum {
                field: "speech outcome",
                value: response.outcome,
            }),
        }
    }
}

trait WireEnum: TryFrom<i32> {
    type Domain;

    fn into_domain(self) -> Option<Self::Domain>;
}

impl From<OutputMode> for wire::OutputMode {
    fn from(mode: OutputMode) -> Self {
        match mode {
            OutputMode::Insert => Self::Insert,
            OutputMode::InsertAndSubmit => Self::InsertAndSubmit,
            OutputMode::InsertOrCopy => Self::InsertOrCopy,
            OutputMode::Copy => Self::Copy,
        }
    }
}

impl WireEnum for wire::OutputMode {
    type Domain = OutputMode;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Insert => Some(OutputMode::Insert),
            Self::InsertAndSubmit => Some(OutputMode::InsertAndSubmit),
            Self::InsertOrCopy => Some(OutputMode::InsertOrCopy),
            Self::Copy => Some(OutputMode::Copy),
            Self::Unspecified => None,
        }
    }
}

impl From<DictationRequest> for wire::StartDictationRequest {
    fn from(request: DictationRequest) -> Self {
        use wire::start_dictation_request::Route;
        let route = match request.route {
            DictationRoute::Deliver(overrides) => Route::Deliver(wire::DeliverRoute {
                output_mode: overrides
                    .output_mode
                    .map(|mode| wire::OutputMode::from(mode) as i32),
                delivery_mode: overrides
                    .delivery_mode
                    .map(|mode| wire::DeliveryMode::from(mode) as i32),
            }),
            DictationRoute::TranscriptOnly => Route::TranscriptOnly(wire::TranscriptOnlyRoute {}),
            DictationRoute::HistoryOnly => Route::HistoryOnly(wire::HistoryOnlyRoute {}),
        };
        Self {
            stop_mode: wire::StopMode::from(request.stop_mode) as i32,
            route: Some(route),
            project: project_to_wire(request.project),
            // A client's dictation keeps Escape: the terminal stops on it.
            escape_cancels: false,
        }
    }
}

impl From<&wire::StartDictationRequest> for EscapeRule {
    fn from(request: &wire::StartDictationRequest) -> Self {
        if request.escape_cancels {
            Self::Cancels
        } else {
            Self::Passes
        }
    }
}

impl TryFrom<wire::StartDictationRequest> for DictationRequest {
    type Error = ProtocolError;

    fn try_from(request: wire::StartDictationRequest) -> Result<Self, Self::Error> {
        use wire::start_dictation_request::Route;
        let stop_mode = decode_enum::<wire::StopMode>(request.stop_mode, "stop mode")?;
        let route = match request.route.ok_or(ProtocolError::MissingBody("route"))? {
            Route::Deliver(deliver) => DictationRoute::Deliver(DictationOverrides {
                output_mode: deliver
                    .output_mode
                    .map(|value| decode_enum::<wire::OutputMode>(value, "output mode"))
                    .transpose()?,
                delivery_mode: deliver
                    .delivery_mode
                    .map(|value| decode_enum::<wire::DeliveryMode>(value, "delivery mode"))
                    .transpose()?,
            }),
            Route::TranscriptOnly(wire::TranscriptOnlyRoute {}) => DictationRoute::TranscriptOnly,
            Route::HistoryOnly(wire::HistoryOnlyRoute {}) => DictationRoute::HistoryOnly,
        };

        Ok(Self {
            stop_mode,
            route,
            project: project_from_wire(request.project)?,
            inputs: aria_kit::audio::Inputs::Any,
        })
    }
}

fn project_to_wire(
    project: aria_voice::dictation::ProjectChoice,
) -> Option<wire::start_dictation_request::Project> {
    use aria_voice::dictation::ProjectChoice;
    use wire::start_dictation_request::Project;
    match project {
        ProjectChoice::Default => None,
        ProjectChoice::Folder(path) => Some(Project::ProjectDirectory(path.as_str().to_owned())),
        ProjectChoice::Off => Some(Project::ProjectVocabularyDisabled(
            wire::ProjectVocabularyDisabled {},
        )),
    }
}

fn project_from_wire(
    project: Option<wire::start_dictation_request::Project>,
) -> Result<aria_voice::dictation::ProjectChoice, ProtocolError> {
    use aria_voice::dictation::ProjectChoice;
    use wire::start_dictation_request::Project;
    Ok(match project {
        None => ProjectChoice::Default,
        Some(Project::ProjectDirectory(path)) => {
            ProjectChoice::Folder(aria_settings::Directory::new(path.into())?)
        }
        Some(Project::ProjectVocabularyDisabled(_)) => ProjectChoice::Off,
    })
}

impl From<aria_indexer::Status> for wire::VocabularyStatus {
    fn from(status: aria_indexer::Status) -> Self {
        use aria_indexer::{Activity, Completeness, Failure, Status};
        use wire::vocabulary_status::Status as Body;
        let body = match status {
            Status::Disabled => Body::Disabled(wire::VocabularyDisabled {}),
            Status::Folder {
                project_root,
                list,
                activity,
            } => Body::Folder(wire::VocabularyFolder {
                project_root: project_root.map(|root| root.to_string_lossy().into_owned()),
                list: list.map(|list| wire::VocabularyList {
                    term_count: list.terms as u64,
                    found_count: list.found as u64,
                    completeness: match list.completeness {
                        Completeness::Whole => wire::VocabularyCompleteness::Whole,
                        Completeness::Partial => wire::VocabularyCompleteness::Partial,
                        Completeness::OutOfTime => wire::VocabularyCompleteness::OutOfTime,
                    } as i32,
                    stale: list.is_stale,
                    parts: list.parts.map(|parts| wire::VocabularyParts {
                        ready: parts.ready as u32,
                        total: parts.total as u32,
                    }),
                }),
                activity: match activity {
                    Activity::Idle => wire::VocabularyActivity::Idle,
                    Activity::Refreshing => wire::VocabularyActivity::Refreshing,
                    Activity::Failed(Failure::Limit) => wire::VocabularyActivity::LimitReached,
                    Activity::Failed(Failure::Refresh) => wire::VocabularyActivity::RefreshFailed,
                    Activity::Failed(Failure::Evicted) => wire::VocabularyActivity::Evicted,
                } as i32,
            }),
        };
        Self { status: Some(body) }
    }
}

impl TryFrom<wire::ListHistoryRequest> for aria_voice::history::HistoryQuery {
    type Error = ProtocolError;

    fn try_from(request: wire::ListHistoryRequest) -> Result<Self, Self::Error> {
        if request.query.len() > Self::MAX_QUERY_BYTES
            || !(1..=100).contains(&request.limit)
            || request
                .before_id
                .is_some_and(|id| id == 0 || id > i64::MAX as u64)
        {
            return Err(ProtocolError::InvalidHistory("query"));
        }
        Ok(Self {
            section: request.section.map(history_section).transpose()?,
            query: request.query,
            before_id: request.before_id,
            limit: request.limit as usize,
            collapse_chats: request.collapse_chats,
        })
    }
}

impl TryFrom<wire::GetChatRequest> for ChatQuery {
    type Error = ProtocolError;

    fn try_from(request: wire::GetChatRequest) -> Result<Self, Self::Error> {
        let limit = request.limit as usize;
        if !(1..=Self::MAX_LIMIT).contains(&limit) {
            return Err(ProtocolError::InvalidHistory("limit"));
        }
        Ok(Self {
            chat: required_chat(request.chat)?,
            before_id: request.before_id.map(history_id).transpose()?,
            limit,
        })
    }
}

impl From<ChatPage> for wire::GetChatResponse {
    fn from(page: ChatPage) -> Self {
        Self {
            entries: page.entries.into_iter().map(Into::into).collect(),
            next_before_id: page.next_before_id,
            quote: page.quote.map(|quote| quote.as_str().to_owned()),
            transcript_entry_id: page.transcript,
        }
    }
}

impl From<ChatQuery> for wire::GetChatRequest {
    fn from(query: ChatQuery) -> Self {
        Self {
            chat: Some(query.chat.into()),
            before_id: query.before_id,
            limit: u32::try_from(query.limit).unwrap_or(u32::MAX),
        }
    }
}

impl TryFrom<wire::GetChatResponse> for ChatPage {
    type Error = ProtocolError;

    fn try_from(page: wire::GetChatResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            entries: page
                .entries
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            next_before_id: history_cursor(page.next_before_id)?,
            quote: page
                .quote
                .map(|quote| Quote::new(quote).map_err(|_| ProtocolError::InvalidHistory("quote")))
                .transpose()?,
            transcript: page.transcript_entry_id.map(history_id).transpose()?,
        })
    }
}

impl From<ChatKey> for wire::DeleteChatRequest {
    fn from(chat: ChatKey) -> Self {
        Self {
            chat: Some(chat.into()),
        }
    }
}

impl TryFrom<wire::DeleteChatRequest> for ChatKey {
    type Error = ProtocolError;

    fn try_from(request: wire::DeleteChatRequest) -> Result<Self, Self::Error> {
        required_chat(request.chat)
    }
}

/// UNSPECIFIED is never a section: an absent filter says "every section".
pub(crate) fn history_section(
    value: i32,
) -> Result<aria_voice::history::HistorySection, ProtocolError> {
    use aria_voice::history::HistorySection;
    match wire::HistorySection::try_from(value) {
        Ok(wire::HistorySection::Dictation) => Ok(HistorySection::Dictation),
        Ok(wire::HistorySection::SystemTranscription) => Ok(HistorySection::SystemTranscription),
        Ok(wire::HistorySection::Chat) => Ok(HistorySection::Chat),
        Ok(wire::HistorySection::Unspecified) | Err(_) => {
            Err(ProtocolError::InvalidHistory("section"))
        }
    }
}

impl From<aria_voice::history::HistorySection> for wire::HistorySection {
    fn from(section: aria_voice::history::HistorySection) -> Self {
        use aria_voice::history::HistorySection;
        match section {
            HistorySection::Dictation => Self::Dictation,
            HistorySection::SystemTranscription => Self::SystemTranscription,
            HistorySection::Chat => Self::Chat,
        }
    }
}

impl From<(u64, Option<&aria_voice::history::Title>)> for wire::RenameHistoryRequest {
    fn from((id, title): (u64, Option<&aria_voice::history::Title>)) -> Self {
        Self {
            id,
            title: title.map(|title| title.as_str().to_owned()),
        }
    }
}

impl TryFrom<wire::RenameHistoryRequest> for (u64, Option<aria_voice::history::Title>) {
    type Error = ProtocolError;

    fn try_from(request: wire::RenameHistoryRequest) -> Result<Self, Self::Error> {
        let title = history_title(request.title.as_deref(), "title")?;
        Ok((history_id(request.id)?, title))
    }
}

impl From<(ChatKey, &ChatName)> for wire::RenameChatRequest {
    fn from((chat, name): (ChatKey, &ChatName)) -> Self {
        Self {
            chat: Some(chat.into()),
            name: name.as_str().to_owned(),
        }
    }
}

impl TryFrom<wire::RenameChatRequest> for (ChatKey, ChatName) {
    type Error = ProtocolError;

    fn try_from(request: wire::RenameChatRequest) -> Result<Self, Self::Error> {
        Ok((required_chat(request.chat)?, ChatName::new(&request.name)?))
    }
}

impl From<ChatKey> for wire::RenameChatResponse {
    fn from(chat: ChatKey) -> Self {
        Self {
            chat: Some(chat.into()),
        }
    }
}

impl TryFrom<wire::RenameChatResponse> for ChatKey {
    type Error = ProtocolError;

    fn try_from(response: wire::RenameChatResponse) -> Result<Self, Self::Error> {
        required_chat(response.chat)
    }
}

fn history_title(
    title: Option<&str>,
    field: &'static str,
) -> Result<Option<aria_voice::history::Title>, ProtocolError> {
    title
        .map(aria_voice::history::Title::new)
        .transpose()
        .map_err(|_| ProtocolError::InvalidHistory(field))
}

impl From<ChatKey> for wire::ChatKey {
    fn from(chat: ChatKey) -> Self {
        Self {
            assistant_id: wire::AssistantId::from(chat.assistant_id) as i32,
            name: chat.name.as_str().to_owned(),
        }
    }
}

fn required_chat(chat: Option<wire::ChatKey>) -> Result<ChatKey, ProtocolError> {
    chat.ok_or(ProtocolError::MissingBody("chat"))?.try_into()
}

impl TryFrom<wire::ChatKey> for ChatKey {
    type Error = ProtocolError;

    fn try_from(chat: wire::ChatKey) -> Result<Self, Self::Error> {
        Ok(Self {
            assistant_id: decode_enum::<wire::AssistantId>(chat.assistant_id, "assistant_id")?,
            name: ChatName::new(&chat.name)?,
        })
    }
}

fn history_content(
    section: i32,
    details: Option<wire::history_entry::Details>,
    chat: Option<wire::ChatKey>,
    mut dictation: aria_voice::history::DictationContent,
    has_error: bool,
) -> Result<aria_voice::history::HistoryContent, ProtocolError> {
    use aria_voice::history::{HistoryContent, HistorySection, TranscriptRead};
    use wire::history_entry::Details;
    let chat = chat.map(ChatKey::try_from).transpose()?;
    // A daemon from before sections sends none, and it kept only dictations.
    if section == wire::HistorySection::Unspecified as i32 && details.is_none() && chat.is_none() {
        return Ok(HistoryContent::Dictation(dictation));
    }
    match (history_section(section)?, details, chat) {
        (HistorySection::Dictation, None, None) => Ok(HistoryContent::Dictation(dictation)),
        (HistorySection::Dictation, Some(Details::RecordingIssue(issue)), None) => {
            dictation.recording_issue = wire::HistoryRecordingIssue::try_from(issue)
                .ok()
                .and_then(WireEnum::into_domain);
            Ok(HistoryContent::Dictation(dictation))
        }
        (HistorySection::SystemTranscription, Some(Details::Transcript(transcript)), None) => {
            let read = match transcript.read.map(wire::HistoryTranscriptRead::try_from) {
                None => None,
                Some(Ok(wire::HistoryTranscriptRead::Whole)) => Some(TranscriptRead::Whole),
                Some(Ok(wire::HistoryTranscriptRead::Truncated)) => Some(TranscriptRead::Truncated),
                Some(Ok(wire::HistoryTranscriptRead::Unavailable)) => {
                    Some(TranscriptRead::Unavailable)
                }
                Some(Ok(wire::HistoryTranscriptRead::Unspecified) | Err(_)) => {
                    return Err(ProtocolError::InvalidHistory("transcript read"));
                }
            };
            Ok(HistoryContent::SystemTranscription {
                transcript: transcript.path.into(),
                read,
            })
        }
        (HistorySection::Chat, Some(Details::Reply(reply)), chat) => {
            Ok(HistoryContent::ask(reply, chat, has_error))
        }
        _ => Err(ProtocolError::InvalidHistory("details")),
    }
}

impl From<aria_voice::history::TranscriptRead> for wire::HistoryTranscriptRead {
    fn from(read: aria_voice::history::TranscriptRead) -> Self {
        use aria_voice::history::TranscriptRead;
        match read {
            TranscriptRead::Whole => Self::Whole,
            TranscriptRead::Truncated => Self::Truncated,
            TranscriptRead::Unavailable => Self::Unavailable,
        }
    }
}

fn history_details(
    content: aria_voice::history::HistoryContent,
) -> Option<wire::history_entry::Details> {
    use aria_voice::history::HistoryContent;
    match content {
        HistoryContent::Dictation(_) => None,
        HistoryContent::Ask { reply, .. } => Some(wire::history_entry::Details::Reply(
            reply.unwrap_or_default(),
        )),
        HistoryContent::SystemTranscription { transcript, read } => Some(
            wire::history_entry::Details::Transcript(wire::HistoryTranscript {
                path: transcript.to_string_lossy().into_owned(),
                read: read.map(|read| wire::HistoryTranscriptRead::from(read) as i32),
            }),
        ),
    }
}

pub(crate) fn history_id(id: u64) -> Result<u64, ProtocolError> {
    if id == 0 || id > i64::MAX as u64 {
        return Err(ProtocolError::InvalidHistory("id"));
    }
    Ok(id)
}

impl TryFrom<wire::RegenerateHistoryRequest> for (u64, aria_voice::history::RetryOptions) {
    type Error = ProtocolError;

    fn try_from(request: wire::RegenerateHistoryRequest) -> Result<Self, Self::Error> {
        let id = history_id(request.id)?;
        if request
            .engine_id
            .as_deref()
            .is_some_and(|engine| aria_settings::config::backend::local(engine).is_none())
        {
            return Err(ProtocolError::InvalidHistory("engine"));
        }
        Ok((
            id,
            aria_voice::history::RetryOptions {
                engine: request.engine_id,
                language: request.language.as_deref().map(str::parse).transpose()?,
            },
        ))
    }
}

impl TryFrom<wire::HistoryEntry> for aria_voice::history::HistoryEntry {
    type Error = ProtocolError;

    fn try_from(entry: wire::HistoryEntry) -> Result<Self, Self::Error> {
        use aria_platform::delivery::Application;
        use aria_voice::history::{
            AudioAvailability, DictationContent, HistorySource, HistoryStatus,
        };
        if entry.id == 0 || entry.id > i64::MAX as u64 {
            return Err(ProtocolError::InvalidHistory("id"));
        }
        let source = match wire::HistorySource::try_from(entry.source) {
            Ok(wire::HistorySource::Local) => HistorySource::Local,
            Ok(wire::HistorySource::Relay) => HistorySource::Relay,
            _ => return Err(ProtocolError::InvalidHistory("source")),
        };
        let status = match wire::HistoryStatus::try_from(entry.status) {
            Ok(wire::HistoryStatus::Success) => HistoryStatus::Success,
            Ok(wire::HistoryStatus::TranscriptionFailed) => HistoryStatus::TranscriptionFailed,
            Ok(wire::HistoryStatus::DeliveryFailed) => HistoryStatus::DeliveryFailed,
            Ok(wire::HistoryStatus::Recovered) => HistoryStatus::Recovered,
            _ => return Err(ProtocolError::InvalidHistory("status")),
        };
        if entry.audio_expire_time.is_some()
            && entry.audio_availability != wire::HistoryAudioAvailability::Available as i32
        {
            return Err(ProtocolError::InvalidHistory("audio expiry"));
        }
        let audio = match wire::HistoryAudioAvailability::try_from(entry.audio_availability) {
            Ok(wire::HistoryAudioAvailability::Unavailable) => AudioAvailability::Unavailable,
            Ok(wire::HistoryAudioAvailability::Expired) => AudioAvailability::Expired,
            Ok(wire::HistoryAudioAvailability::Available) => AudioAvailability::Available {
                expires_at_ms: millis(
                    since_epoch(entry.audio_expire_time, "audio_expire_time")?,
                    "audio_expire_time",
                )?,
            },
            _ => return Err(ProtocolError::InvalidHistory("audio")),
        };
        let dictation = DictationContent {
            language: entry.language,
            engine: entry.engine_id,
            own_voice_only: false,
            audio,
            recording_issue: None,
            retrying: entry.regenerating,
        };
        Ok(Self {
            id: entry.id,
            title: history_title(entry.title.as_deref(), "title")?,
            content: history_content(
                entry.section,
                entry.details,
                entry.chat,
                dictation,
                entry.error.is_some(),
            )?,
            created_at_ms: millis(
                since_epoch(entry.create_time, "create_time")?,
                "create_time",
            )?,
            duration_ms: entry
                .duration
                .map(|span| millis(duration(span, "duration")?, "duration"))
                .transpose()?,
            source,
            application: entry.application.map(|app| Application {
                name: app.name,
                bundle_id: app.bundle_id,
            }),
            project: entry.project_directory.map(std::path::PathBuf::from),
            text: entry.text,
            complete: entry.transcription_complete,
            result_count: entry.result_count,
            status,
            error: entry.error.map(TryInto::try_into).transpose()?,
            warning: entry.warning,
            deletion_pending: entry.deletion_pending,
        })
    }
}

impl From<aria_voice::history::HistoryEntry> for wire::RenameHistoryResponse {
    fn from(entry: aria_voice::history::HistoryEntry) -> Self {
        Self {
            entry: Some(entry.into()),
        }
    }
}

impl TryFrom<wire::RenameHistoryResponse> for aria_voice::history::HistoryEntry {
    type Error = ProtocolError;

    fn try_from(response: wire::RenameHistoryResponse) -> Result<Self, Self::Error> {
        response
            .entry
            .ok_or(ProtocolError::MissingBody("history entry"))?
            .try_into()
    }
}

impl TryFrom<wire::ListHistoryResponse> for aria_voice::history::HistoryPage {
    type Error = ProtocolError;

    fn try_from(page: wire::ListHistoryResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            entries: page
                .entries
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            next_before_id: history_cursor(page.next_before_id)?,
            warning: page.warning,
        })
    }
}

fn history_cursor(id: Option<u64>) -> Result<Option<u64>, ProtocolError> {
    if id.is_some_and(|id| id == 0 || id > i64::MAX as u64) {
        return Err(ProtocolError::InvalidHistory("cursor"));
    }
    Ok(id)
}

impl From<aria_voice::history::HistoryEntry> for wire::HistoryEntry {
    fn from(entry: aria_voice::history::HistoryEntry) -> Self {
        use aria_voice::history::{
            AudioAvailability, HistoryContent, HistorySource, HistoryStatus,
        };
        let (audio, audio_expire_time) = match entry.audio() {
            AudioAvailability::Unavailable => (wire::HistoryAudioAvailability::Unavailable, None),
            AudioAvailability::Expired => (wire::HistoryAudioAvailability::Expired, None),
            AudioAvailability::Available { expires_at_ms } => (
                wire::HistoryAudioAvailability::Available,
                Some(wire_time(Duration::from_millis(expires_at_ms))),
            ),
        };
        let section = wire::HistorySection::from(entry.content.section()) as i32;
        let chat = entry.content.chat().cloned().map(wire::ChatKey::from);
        let (details, dictation) = match entry.content {
            HistoryContent::Dictation(dictation) => {
                let issue = dictation.recording_issue.map(|issue| {
                    wire::history_entry::Details::RecordingIssue(wire::HistoryRecordingIssue::from(
                        issue,
                    ) as i32)
                });
                (issue, Some(dictation))
            }
            content => (history_details(content), None),
        };
        let regenerating = dictation
            .as_ref()
            .is_some_and(|dictation| dictation.retrying);
        let (language, engine_id) = dictation
            .map(|dictation| (dictation.language, dictation.engine))
            .unwrap_or_default();
        Self {
            id: entry.id,
            title: entry.title.map(|title| title.as_str().to_owned()),
            section,
            create_time: Some(wire_time(Duration::from_millis(entry.created_at_ms))),
            duration: entry
                .duration_ms
                .map(|ms| wire_duration(Duration::from_millis(ms))),
            source: match entry.source {
                HistorySource::Local => wire::HistorySource::Local,
                HistorySource::Relay => wire::HistorySource::Relay,
            } as i32,
            application: entry.application.map(|app| wire::HistoryApplication {
                name: app.name,
                bundle_id: app.bundle_id,
            }),
            project_directory: entry
                .project
                .map(|project| project.to_string_lossy().into_owned()),
            text: entry.text,
            transcription_complete: entry.complete,
            details,
            result_count: entry.result_count,
            engine_id,
            language,
            status: match entry.status {
                HistoryStatus::Success => wire::HistoryStatus::Success,
                HistoryStatus::TranscriptionFailed => wire::HistoryStatus::TranscriptionFailed,
                HistoryStatus::DeliveryFailed => wire::HistoryStatus::DeliveryFailed,
                HistoryStatus::Recovered => wire::HistoryStatus::Recovered,
            } as i32,
            error: entry.error.map(Into::into),
            warning: entry.warning,
            audio_availability: audio as i32,
            audio_expire_time,
            regenerating,
            deletion_pending: entry.deletion_pending,
            can_regenerate: audio == wire::HistoryAudioAvailability::Available
                && !regenerating
                && !entry.deletion_pending,
            chat,
            session_id: None,
            transcript_chat: None,
        }
    }
}

pub(crate) struct OpenedEntry {
    pub(crate) entry: aria_voice::history::HistoryEntry,
    /// The session whose transcript can be changed.
    pub(crate) session_id: Option<String>,
    pub(crate) chat: Option<ChatKey>,
}

impl From<OpenedEntry> for wire::HistoryEntry {
    fn from(opened: OpenedEntry) -> Self {
        Self {
            session_id: opened.session_id,
            transcript_chat: opened.chat.map(Into::into),
            ..opened.entry.into()
        }
    }
}

/// List carries only the start of each text.
fn cut_for_list(text: &mut String) {
    let mut end = text.len().min(512);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

impl TryFrom<wire::PromptResult> for PromptResult {
    type Error = ProtocolError;

    fn try_from(result: wire::PromptResult) -> Result<Self, Self::Error> {
        Ok(Self {
            id: result.id,
            created_at_ms: millis(
                since_epoch(result.create_time, "create_time")?,
                "create_time",
            )?,
            prompt_name: result.prompt_name,
            text: result.text,
        })
    }
}

impl From<PromptResult> for wire::PromptResult {
    fn from(result: PromptResult) -> Self {
        Self {
            id: result.id,
            create_time: Some(wire_time(Duration::from_millis(result.created_at_ms))),
            prompt_name: result.prompt_name,
            text: result.text,
        }
    }
}

impl From<Vec<PromptResult>> for wire::HistoryThread {
    fn from(results: Vec<PromptResult>) -> Self {
        Self {
            results: results.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<wire::HistoryThread> for Vec<PromptResult> {
    type Error = ProtocolError;

    fn try_from(thread: wire::HistoryThread) -> Result<Self, Self::Error> {
        thread.results.into_iter().map(TryInto::try_into).collect()
    }
}

impl From<aria_voice::history::HistoryPage> for wire::ListHistoryResponse {
    fn from(page: aria_voice::history::HistoryPage) -> Self {
        Self {
            entries: page
                .entries
                .into_iter()
                .map(|entry| {
                    let mut entry = wire::HistoryEntry::from(entry);
                    cut_for_list(&mut entry.text);
                    if let Some(wire::history_entry::Details::Reply(reply)) = &mut entry.details {
                        cut_for_list(reply);
                    }
                    entry
                })
                .collect(),
            next_before_id: page.next_before_id,
            warning: page.warning,
        }
    }
}

impl TryFrom<wire::VocabularyRequest> for Option<aria_settings::Directory> {
    type Error = ProtocolError;

    fn try_from(request: wire::VocabularyRequest) -> Result<Self, Self::Error> {
        request
            .directory
            .map(|path| aria_settings::Directory::new(path.into()).map_err(Into::into))
            .transpose()
    }
}

const MAX_LISTED: u64 = aria_indexer::MAX_LISTED as u64;
const MAX_FOUND: u64 = aria_indexer::MAX_FOUND as u64;

impl TryFrom<wire::VocabularyStatus> for aria_indexer::Status {
    type Error = ProtocolError;
    fn try_from(status: wire::VocabularyStatus) -> Result<Self, Self::Error> {
        use aria_indexer::{Activity, Completeness, Failure, List, MAX_PARTS, Parts};
        use wire::vocabulary_status::Status as Body;
        let folder = match status.status {
            Some(Body::Disabled(_)) => return Ok(Self::Disabled),
            Some(Body::Folder(folder)) => folder,
            None => return Err(ProtocolError::MissingBody("vocabulary status")),
        };
        let list = folder
            .list
            .map(|list| {
                for (field, count, limit) in [
                    ("term count", list.term_count, MAX_LISTED),
                    ("found count", list.found_count, MAX_FOUND),
                ] {
                    if count > limit {
                        return Err(ProtocolError::InvalidVocabularyCount(field, count));
                    }
                }
                let completeness = match wire::VocabularyCompleteness::try_from(list.completeness) {
                    Ok(wire::VocabularyCompleteness::Whole) => Completeness::Whole,
                    Ok(wire::VocabularyCompleteness::Partial) => Completeness::Partial,
                    Ok(wire::VocabularyCompleteness::OutOfTime) => Completeness::OutOfTime,
                    Ok(wire::VocabularyCompleteness::Unspecified) | Err(_) => {
                        return Err(ProtocolError::InvalidEnum {
                            field: "vocabulary completeness",
                            value: list.completeness,
                        });
                    }
                };
                let parts = match list.parts {
                    None => None,
                    Some(wire::VocabularyParts { ready, total }) => {
                        if u64::from(total) > MAX_PARTS as u64 {
                            return Err(ProtocolError::InvalidVocabularyCount(
                                "total parts",
                                total.into(),
                            ));
                        }
                        if ready > total {
                            return Err(ProtocolError::InvalidVocabularyCount(
                                "ready parts",
                                ready.into(),
                            ));
                        }
                        Some(Parts {
                            ready: ready as usize,
                            total: total as usize,
                        })
                    }
                };
                Ok(List {
                    terms: list.term_count as usize,
                    found: list.found_count as usize,
                    completeness,
                    is_stale: list.stale,
                    parts,
                })
            })
            .transpose()?;
        let activity = match wire::VocabularyActivity::try_from(folder.activity) {
            Ok(wire::VocabularyActivity::Idle) => Activity::Idle,
            Ok(wire::VocabularyActivity::Refreshing) => Activity::Refreshing,
            Ok(wire::VocabularyActivity::LimitReached) => Activity::Failed(Failure::Limit),
            Ok(wire::VocabularyActivity::RefreshFailed) => Activity::Failed(Failure::Refresh),
            Ok(wire::VocabularyActivity::Evicted) => Activity::Failed(Failure::Evicted),
            Ok(wire::VocabularyActivity::Unspecified) | Err(_) => {
                return Err(ProtocolError::InvalidEnum {
                    field: "vocabulary activity",
                    value: folder.activity,
                });
            }
        };
        Ok(Self::Folder {
            project_root: folder.project_root.map(std::path::PathBuf::from),
            list,
            activity,
        })
    }
}

impl From<aria_indexer::dictionary::AddWordOutcome> for wire::AddWordResponse {
    fn from(added: aria_indexer::dictionary::AddWordOutcome) -> Self {
        use aria_indexer::dictionary::AddWordOutcome;
        let outcome = match added {
            AddWordOutcome::Added => wire::AddWordOutcome::Added,
            AddWordOutcome::AlreadyListed => wire::AddWordOutcome::AlreadyListed,
        };
        Self {
            outcome: outcome.into(),
        }
    }
}

impl TryFrom<wire::AddWordResponse> for aria_indexer::dictionary::AddWordOutcome {
    type Error = ProtocolError;
    fn try_from(response: wire::AddWordResponse) -> Result<Self, Self::Error> {
        match wire::AddWordOutcome::try_from(response.outcome) {
            Ok(wire::AddWordOutcome::Added) => Ok(Self::Added),
            Ok(wire::AddWordOutcome::AlreadyListed) => Ok(Self::AlreadyListed),
            Ok(wire::AddWordOutcome::Unspecified) | Err(_) => Err(ProtocolError::InvalidEnum {
                field: "add word outcome",
                value: response.outcome,
            }),
        }
    }
}

impl From<aria_indexer::dictionary::RemoveWordOutcome> for wire::RemoveWordResponse {
    fn from(removed: aria_indexer::dictionary::RemoveWordOutcome) -> Self {
        use aria_indexer::dictionary::RemoveWordOutcome;
        let outcome = match removed {
            RemoveWordOutcome::Removed => wire::RemoveWordOutcome::Removed,
            RemoveWordOutcome::NotListed => wire::RemoveWordOutcome::NotListed,
        };
        Self {
            outcome: outcome.into(),
        }
    }
}

impl TryFrom<wire::RemoveWordResponse> for aria_indexer::dictionary::RemoveWordOutcome {
    type Error = ProtocolError;
    fn try_from(response: wire::RemoveWordResponse) -> Result<Self, Self::Error> {
        match wire::RemoveWordOutcome::try_from(response.outcome) {
            Ok(wire::RemoveWordOutcome::Removed) => Ok(Self::Removed),
            Ok(wire::RemoveWordOutcome::NotListed) => Ok(Self::NotListed),
            Ok(wire::RemoveWordOutcome::Unspecified) | Err(_) => Err(ProtocolError::InvalidEnum {
                field: "remove word outcome",
                value: response.outcome,
            }),
        }
    }
}

impl From<DeliveryMode> for wire::DeliveryMode {
    fn from(mode: DeliveryMode) -> Self {
        match mode {
            DeliveryMode::Complete => Self::Complete,
            DeliveryMode::Streaming => Self::Streaming,
        }
    }
}

impl From<VocabularyReadiness> for wire::VocabularyReadiness {
    fn from(readiness: VocabularyReadiness) -> Self {
        match readiness {
            VocabularyReadiness::Loading => Self::Loading,
            VocabularyReadiness::Ready => Self::Ready,
            VocabularyReadiness::Empty => Self::Empty,
        }
    }
}

impl WireEnum for wire::VocabularyReadiness {
    type Domain = VocabularyReadiness;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Unspecified => None,
            Self::Loading => Some(VocabularyReadiness::Loading),
            Self::Ready => Some(VocabularyReadiness::Ready),
            Self::Empty => Some(VocabularyReadiness::Empty),
        }
    }
}

impl From<RecordingIssue> for wire::HistoryRecordingIssue {
    fn from(issue: RecordingIssue) -> Self {
        match issue {
            RecordingIssue::Gap => Self::Gap,
            RecordingIssue::Truncated => Self::Truncated,
        }
    }
}

impl WireEnum for wire::HistoryRecordingIssue {
    type Domain = RecordingIssue;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Unspecified => None,
            Self::Gap => Some(RecordingIssue::Gap),
            Self::Truncated => Some(RecordingIssue::Truncated),
        }
    }
}

impl From<Loudness> for wire::Loudness {
    fn from(loudness: Loudness) -> Self {
        match loudness {
            Loudness::TooQuiet => Self::TooQuiet,
            Loudness::Audible => Self::Audible,
        }
    }
}

impl WireEnum for wire::Loudness {
    type Domain = Loudness;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Unspecified => None,
            Self::TooQuiet => Some(Loudness::TooQuiet),
            Self::Audible => Some(Loudness::Audible),
        }
    }
}

impl From<StreamingUnavailable> for wire::StreamingUnavailable {
    fn from(reason: StreamingUnavailable) -> Self {
        match reason {
            StreamingUnavailable::Copy => Self::Copy,
            StreamingUnavailable::Platform => Self::Platform,
            StreamingUnavailable::Model => Self::Model,
        }
    }
}

impl WireEnum for wire::StreamingUnavailable {
    type Domain = StreamingUnavailable;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Unspecified => None,
            Self::Copy => Some(StreamingUnavailable::Copy),
            Self::Platform => Some(StreamingUnavailable::Platform),
            Self::Model => Some(StreamingUnavailable::Model),
        }
    }
}

impl From<TranscriptRoute> for wire::TranscriptRoute {
    fn from(route: TranscriptRoute) -> Self {
        match route {
            TranscriptRoute::Deliver => Self::Deliver,
            TranscriptRoute::TranscriptOnly => Self::TranscriptOnly,
            TranscriptRoute::HistoryOnly => Self::HistoryOnly,
        }
    }
}

impl WireEnum for wire::TranscriptRoute {
    type Domain = TranscriptRoute;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Deliver => Some(TranscriptRoute::Deliver),
            Self::TranscriptOnly => Some(TranscriptRoute::TranscriptOnly),
            Self::HistoryOnly => Some(TranscriptRoute::HistoryOnly),
            Self::Unspecified => None,
        }
    }
}

impl WireEnum for wire::DeliveryMode {
    type Domain = DeliveryMode;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Complete => Some(DeliveryMode::Complete),
            Self::Streaming => Some(DeliveryMode::Streaming),
            Self::Unspecified => None,
        }
    }
}

impl From<AudioRetention> for wire::AudioRetention {
    fn from(retention: AudioRetention) -> Self {
        match retention {
            AudioRetention::UntilFinal => Self::UntilFinal,
            AudioRetention::OneDay => Self::OneDay,
            AudioRetention::WithTranscript => Self::WithTranscript,
        }
    }
}

impl WireEnum for wire::AudioRetention {
    type Domain = AudioRetention;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::UntilFinal => Some(AudioRetention::UntilFinal),
            Self::OneDay => Some(AudioRetention::OneDay),
            Self::WithTranscript => Some(AudioRetention::WithTranscript),
            Self::Unspecified => None,
        }
    }
}

impl From<AriaKey> for wire::AriaKey {
    fn from(key: AriaKey) -> Self {
        match key {
            AriaKey::RightOption => Self::RightOption,
            AriaKey::Fn => Self::Fn,
        }
    }
}

impl WireEnum for wire::AriaKey {
    type Domain = AriaKey;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::RightOption => Some(AriaKey::RightOption),
            Self::Fn => Some(AriaKey::Fn),
            Self::Unspecified => None,
        }
    }
}

impl From<(u64, SettingsPatch)> for wire::UpdateSettingsRequest {
    fn from((expected_revision, patch): (u64, SettingsPatch)) -> Self {
        Self {
            expected_revision,
            patch: Some(patch.into()),
            supported_assistant_ids: assistant_ids(),
        }
    }
}

impl TryFrom<wire::CheckSettingsRequest> for SettingsPatch {
    type Error = ProtocolError;

    fn try_from(check: wire::CheckSettingsRequest) -> Result<Self, Self::Error> {
        check
            .patch
            .ok_or(ProtocolError::MissingSettingsPatch)?
            .try_into()
    }
}

impl TryFrom<wire::UpdateSettingsRequest> for (u64, SettingsPatch) {
    type Error = ProtocolError;

    fn try_from(update: wire::UpdateSettingsRequest) -> Result<Self, Self::Error> {
        let patch = update.patch.ok_or(ProtocolError::MissingSettingsPatch)?;
        Ok((update.expected_revision, patch.try_into()?))
    }
}

fn decode_assistant_models(
    entries: Vec<wire::AssistantModelSetting>,
) -> Result<BTreeMap<AssistantId, String>, ProtocolError> {
    let mut models = BTreeMap::new();
    for entry in entries {
        let assistant_id = decode_enum::<wire::AssistantId>(entry.assistant_id, "assistant_id")?;
        if !aria_settings::is_valid_model_id(&entry.model_id) {
            return Err(ProtocolError::InvalidModelId);
        }
        if models.insert(assistant_id, entry.model_id).is_some() {
            return Err(ProtocolError::DuplicateAssistantModel);
        }
    }
    Ok(models)
}

fn encode_assistant_models(
    models: &BTreeMap<AssistantId, String>,
) -> Vec<wire::AssistantModelSetting> {
    models
        .iter()
        .map(|(assistant_id, model_id)| wire::AssistantModelSetting {
            assistant_id: wire::AssistantId::from(*assistant_id) as i32,
            model_id: model_id.clone(),
        })
        .collect()
}

impl TryFrom<wire::SettingsSnapshot> for SettingsSnapshot {
    type Error = ProtocolError;

    fn try_from(snapshot: wire::SettingsSnapshot) -> Result<Self, Self::Error> {
        let settings = snapshot.settings.ok_or(ProtocolError::MissingSettings)?;
        let streaming_unavailable = snapshot
            .streaming_unavailable
            .iter()
            .map(|entry| {
                Ok(StreamingUnavailableOutput {
                    output_mode: decode_enum::<wire::OutputMode>(entry.output_mode, "output mode")?,
                    reason: decode_enum::<wire::StreamingUnavailable>(
                        entry.reason,
                        "streaming unavailable reason",
                    )?,
                })
            })
            .collect::<Result<StreamingSupport, ProtocolError>>()?;
        let transcripts_dir = snapshot.transcripts_dir.into();
        Ok(Self {
            revision: snapshot.revision,
            streaming_unavailable,
            transcripts_dir,
            settings: Settings {
                output_mode: decode_enum::<wire::OutputMode>(settings.output_mode, "output mode")?,
                delivery_mode: decode_enum::<wire::DeliveryMode>(
                    settings.delivery_mode,
                    "delivery mode",
                )?,
                silence_duration: SilenceDuration::new(Duration::from_millis(
                    settings.silence_duration_ms,
                ))?,
                auto_stop: settings
                    .auto_stop_ms
                    .map(|milliseconds| AutoStop::new(Duration::from_millis(milliseconds)))
                    .transpose()?,
                microphone: settings.microphone.parse()?,
                hold_microphone: settings.hold_microphone,
                mute_sound: settings.mute_sound,
                return_sends: settings.return_sends,
                cleanup_enabled: settings.cleanup_enabled,
                cleanup_fillers: settings.cleanup_fillers,
                cleanup_backtrack: settings.cleanup_backtrack,
                cleanup_llm_enabled: settings.cleanup_llm_enabled,
                // File-only setting, not carried on the wire.
                cleanup_llm_model: None,
                own_voice_only: settings.own_voice_only,
                vocabulary_enabled: settings.vocabulary_enabled,
                vocabulary_dir: settings
                    .vocabulary_dir
                    .map(|path| aria_settings::Directory::new(path.into()))
                    .transpose()?,
                history_enabled: settings.history_enabled,
                history_keep_audio: settings.history_keep_audio,
                // An older daemon sends none.
                transcription_language: if settings.transcription_language.is_empty() {
                    aria_kit::transcription::Language::Automatic
                } else {
                    settings.transcription_language.parse()?
                },
                transcription_audio_retention: if settings.transcription_audio_retention
                    == wire::AudioRetention::Unspecified as i32
                {
                    AudioRetention::default()
                } else {
                    decode_enum::<wire::AudioRetention>(
                        settings.transcription_audio_retention,
                        "audio retention",
                    )?
                },
                transcription_call_alerts: settings.transcription_call_alerts,
                transcription_after_call: if settings.transcription_after_call.is_empty() {
                    AfterCall::default()
                } else {
                    settings.transcription_after_call.parse()?
                },
                stats_enabled: settings.stats_enabled,
                assistant_id: settings
                    .assistant_id
                    .map(|value| decode_enum::<wire::AssistantId>(value, "assistant_id"))
                    .transpose()?,
                assistant_models: decode_assistant_models(settings.assistant_models)?,
                memory_enabled: settings.memory_enabled,
                prompts: settings
                    .prompts
                    .ok_or(ProtocolError::MissingBody("prompts"))?
                    .try_into()?,
                application_overrides: settings
                    .application_overrides
                    .ok_or(ProtocolError::MissingBody("application overrides"))?
                    .try_into()?,
                aria_key: decode_enum::<wire::AriaKey>(settings.aria_key, "hotkey key")?,
                ask_shortcut: Option::<Shortcut>::try_from(
                    settings
                        .ask_shortcut
                        .ok_or(ProtocolError::MissingBody("ask hotkey"))?,
                )?,
                prompt_list_shortcut: Option::<Shortcut>::try_from(
                    settings
                        .prompt_list_shortcut
                        .ok_or(ProtocolError::MissingBody("prompt list hotkey"))?,
                )?,
                phone_submits: settings.phone_submits,
                stt_language: settings.stt_language.parse()?,
                tts_rate: SpeakingRate::new(settings.tts_rate as f32)
                    .map_err(ProtocolError::InvalidSpeakingRate)?,
                provider_endpoint: settings
                    .provider_endpoint
                    .as_deref()
                    .map(LocalProvider::new)
                    .transpose()?,
            },
        })
    }
}

pub(crate) fn assistant_ids() -> Vec<i32> {
    AssistantId::ALL
        .iter()
        .map(|&id| wire::AssistantId::from(id) as i32)
        .collect()
}

pub(crate) fn supports_assistant(ids: &[i32], id: AssistantId) -> bool {
    if ids.is_empty() {
        matches!(
            id,
            AssistantId::ClaudeCode | AssistantId::Codex | AssistantId::LocalModel
        )
    } else {
        ids.contains(&(wire::AssistantId::from(id) as i32))
    }
}

impl wire::ListAssistantsRequest {
    pub(super) fn all() -> Self {
        Self {
            supported_ids: assistant_ids(),
        }
    }

    pub(crate) fn assistant_ids(self) -> impl Iterator<Item = AssistantId> {
        shared_assistants(self.supported_ids, &[])
    }
}

fn shared_assistants(
    ids: Vec<i32>,
    additional_defaults: &'static [AssistantId],
) -> impl Iterator<Item = AssistantId> {
    AssistantId::ALL.iter().copied().filter(move |&id| {
        supports_assistant(&ids, id) || (ids.is_empty() && additional_defaults.contains(&id))
    })
}

impl wire::ListModelCatalogRequest {
    pub(crate) fn assistant_ids(self) -> impl Iterator<Item = AssistantId> {
        shared_assistants(self.supported_ids, &[AssistantId::Antigravity])
    }
}

impl From<Vec<(AssistantId, AssistantStatus)>> for wire::ListAssistantsResponse {
    fn from(assistants: Vec<(AssistantId, AssistantStatus)>) -> Self {
        Self {
            assistants: assistants.into_iter().map(wire::Assistant::from).collect(),
        }
    }
}

impl TryFrom<wire::ListAssistantsResponse> for Vec<CheckedAssistant> {
    type Error = ProtocolError;

    fn try_from(response: wire::ListAssistantsResponse) -> Result<Self, Self::Error> {
        response
            .assistants
            .into_iter()
            .map(CheckedAssistant::try_from)
            .collect()
    }
}

impl From<AssistantModel> for wire::AssistantModel {
    fn from(model: AssistantModel) -> Self {
        Self {
            id: model.id,
            name: model.name,
        }
    }
}

impl TryFrom<wire::AssistantModel> for AssistantModel {
    type Error = ProtocolError;

    fn try_from(model: wire::AssistantModel) -> Result<Self, Self::Error> {
        let model = Self {
            id: model.id,
            name: model.name,
        };
        if !model.is_valid() {
            return Err(ProtocolError::InvalidModelId);
        }
        Ok(model)
    }
}

impl From<Vec<AssistantModel>> for wire::ListAssistantModelsResponse {
    fn from(models: Vec<AssistantModel>) -> Self {
        Self {
            models: models.into_iter().map(wire::AssistantModel::from).collect(),
        }
    }
}

impl TryFrom<wire::ListAssistantModelsResponse> for Vec<AssistantModel> {
    type Error = ProtocolError;

    fn try_from(response: wire::ListAssistantModelsResponse) -> Result<Self, Self::Error> {
        response
            .models
            .into_iter()
            .map(AssistantModel::try_from)
            .collect()
    }
}

impl From<(AssistantId, AssistantStatus)> for wire::Assistant {
    fn from((id, status): (AssistantId, AssistantStatus)) -> Self {
        Self {
            id: wire::AssistantId::from(id) as i32,
            name: id.display_name().to_owned(),
            status: wire::AssistantStatus::from(&status) as i32,
            fix: status.fix().unwrap_or_default(),
            needs_model: id.needs_model(),
            kind: Some(match AssistantKind::of(id) {
                AssistantKind::CommandLineApp(app) => {
                    wire::assistant::Kind::CommandLineApp(app.into())
                }
                AssistantKind::ModelServer(server) => {
                    wire::assistant::Kind::ModelServer(wire::AssistantModelServer {
                        setup_url: server.setup_url.to_owned(),
                    })
                }
            }),
        }
    }
}

impl From<ModelGroup> for wire::ListModelCatalogResponse {
    fn from(group: ModelGroup) -> Self {
        Self {
            assistant: Some((group.assistant_id, group.status).into()),
            is_fallback_assistant: group.assistant_id == AssistantId::DEFAULT,
            sources: group.sources.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<ModelSource> for wire::ModelCatalogSource {
    fn from(source: ModelSource) -> Self {
        let mut other_aliases = std::collections::HashMap::new();
        if source.server.is_some()
            && let Ok(models) = &source.models
        {
            for model in models {
                if let Some(alias) = aria_provider::Client::implicit_model_id(&model.id)
                    && source
                        .saved_alias
                        .as_ref()
                        .is_none_or(|(saved, _)| saved != alias)
                {
                    other_aliases.insert(alias.to_owned(), model.id.clone());
                }
            }
            if !other_aliases.is_empty() {
                for model in models {
                    other_aliases.remove(&model.id);
                }
            }
        }
        let (models, failure) = match source.models {
            Ok(models) => (models.into_iter().map(Into::into).collect(), None),
            Err(code) => (Vec::new(), Some(error_code_to_wire(code))),
        };
        Self {
            endpoint: source.server.map(|server| server.endpoint().to_owned()),
            models,
            failure,
            other_aliases,
            saved_alias: source
                .saved_alias
                .map(|(saved_id, listed_id)| wire::ModelCatalogAlias {
                    saved_id,
                    listed_id,
                }),
        }
    }
}

impl From<Vec<FoundModelServer>> for wire::FindModelServersResponse {
    fn from(servers: Vec<FoundModelServer>) -> Self {
        Self {
            servers: servers
                .into_iter()
                .map(|server| wire::FoundModelServer {
                    endpoint: server.provider.endpoint().to_owned(),
                    model_count: u32::try_from(server.model_count).unwrap_or(u32::MAX),
                })
                .collect(),
        }
    }
}

impl From<&CommandLineApp> for wire::AssistantCommandLineApp {
    fn from(app: &CommandLineApp) -> Self {
        Self {
            install_url: app.install_url.to_owned(),
            sign_in_methods: app
                .sign_in_methods
                .iter()
                .map(|&method| wire::SignInMethod::from(method) as i32)
                .collect(),
            browser: match app.browser {
                BrowserOpener::App => wire::AssistantBrowserOpener::App,
                BrowserOpener::Client => wire::AssistantBrowserOpener::Client,
            } as i32,
            exclusive: app.exclusive,
            permission: app.permission.map(str::to_owned),
            terminal: Some(wire::AssistantTerminalSignIn {
                command: app.terminal.command.to_owned(),
                replaces: app.terminal.replaces,
            }),
            status_command: app.status_command.to_owned(),
        }
    }
}

impl From<&AssistantStatus> for wire::AssistantStatus {
    fn from(status: &AssistantStatus) -> Self {
        match status {
            AssistantStatus::Ready => Self::Ready,
            AssistantStatus::NotInstalled { .. } => Self::NotInstalled,
            AssistantStatus::SignedOut { .. } => Self::SignedOut,
            AssistantStatus::NotConfigured { .. } => Self::NotConfigured,
            AssistantStatus::Unreachable { .. } => Self::Unreachable,
            AssistantStatus::ModelMissing { .. } => Self::ModelMissing,
            AssistantStatus::ModelUnset { .. } => Self::ModelUnset,
            AssistantStatus::Unchecked(_) => Self::Unchecked,
        }
    }
}

impl WireEnum for wire::AssistantStatus {
    type Domain = AssistantReadiness;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Ready => Some(AssistantReadiness::Ready),
            Self::NotInstalled => Some(AssistantReadiness::NotInstalled),
            Self::SignedOut => Some(AssistantReadiness::SignedOut),
            Self::NotConfigured => Some(AssistantReadiness::NotConfigured),
            Self::Unreachable => Some(AssistantReadiness::Unreachable),
            Self::ModelMissing => Some(AssistantReadiness::ModelMissing),
            Self::ModelUnset => Some(AssistantReadiness::ModelUnset),
            Self::Unchecked => Some(AssistantReadiness::Unchecked),
            Self::Unspecified => None,
        }
    }
}

impl TryFrom<wire::Assistant> for CheckedAssistant {
    type Error = ProtocolError;

    fn try_from(assistant: wire::Assistant) -> Result<Self, Self::Error> {
        Ok(Self {
            assistant_id: decode_enum::<wire::AssistantId>(assistant.id, "assistant.id")?,
            status: decode_enum::<wire::AssistantStatus>(assistant.status, "assistant.status")?,
            fix: (!assistant.fix.is_empty()).then_some(assistant.fix),
        })
    }
}

impl TryFrom<wire::ListAssistantModelsRequest> for AssistantId {
    type Error = ProtocolError;

    fn try_from(request: wire::ListAssistantModelsRequest) -> Result<Self, Self::Error> {
        decode_enum::<wire::AssistantId>(request.assistant_id, "assistant_id")
    }
}

impl TryFrom<wire::CheckAssistantRequest> for (AssistantId, bool) {
    type Error = ProtocolError;

    fn try_from(request: wire::CheckAssistantRequest) -> Result<Self, Self::Error> {
        let assistant_id = decode_enum::<wire::AssistantId>(request.assistant_id, "assistant_id")?;
        Ok((assistant_id, request.wait_for_sign_in))
    }
}

impl From<(AssistantId, AssistantStatus)> for wire::CheckAssistantResponse {
    fn from(checked: (AssistantId, AssistantStatus)) -> Self {
        Self {
            assistant: Some(checked.into()),
        }
    }
}

impl TryFrom<wire::SignInAssistantRequest> for (AssistantId, SignInMethod) {
    type Error = ProtocolError;

    fn try_from(request: wire::SignInAssistantRequest) -> Result<Self, Self::Error> {
        let assistant_id = decode_enum::<wire::AssistantId>(request.assistant_id, "assistant_id")?;
        let method = decode_enum::<wire::SignInMethod>(request.method, "method")?;
        if AssistantKind::of(assistant_id).signs_in_with(method) {
            Ok((assistant_id, method))
        } else {
            Err(ProtocolError::UnsupportedSignIn(assistant_id))
        }
    }
}

impl WireEnum for wire::SignInMethod {
    type Domain = SignInMethod;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Browser => Some(SignInMethod::Browser),
            Self::DeviceCode => Some(SignInMethod::DeviceCode),
            Self::Unspecified => None,
        }
    }
}

impl From<SignInMethod> for wire::SignInMethod {
    fn from(method: SignInMethod) -> Self {
        match method {
            SignInMethod::Browser => Self::Browser,
            SignInMethod::DeviceCode => Self::DeviceCode,
        }
    }
}

impl From<SignInProgress> for wire::SignInAssistantResponse {
    fn from(progress: SignInProgress) -> Self {
        use wire::sign_in_assistant_response::Event;
        let event = match progress {
            SignInProgress::Link(url) => Event::Link(url),
            SignInProgress::DeviceCode {
                verification_url,
                user_code,
            } => Event::DeviceCode(wire::SignInDeviceCode {
                verification_url,
                user_code,
            }),
        };
        Self { event: Some(event) }
    }
}

impl From<(AssistantId, AssistantStatus)> for wire::SignInAssistantResponse {
    fn from(checked: (AssistantId, AssistantStatus)) -> Self {
        Self {
            event: Some(wire::sign_in_assistant_response::Event::Assistant(
                checked.into(),
            )),
        }
    }
}

pub(crate) enum SignInEvent {
    Offered(SignInProgress),
    Checked(CheckedAssistant),
}

impl TryFrom<wire::sign_in_assistant_response::Event> for SignInEvent {
    type Error = ProtocolError;

    fn try_from(event: wire::sign_in_assistant_response::Event) -> Result<Self, Self::Error> {
        use wire::sign_in_assistant_response::Event;
        Ok(match event {
            Event::Link(url) => Self::Offered(SignInProgress::Link(url)),
            Event::DeviceCode(code) => Self::Offered(SignInProgress::DeviceCode {
                verification_url: code.verification_url,
                user_code: code.user_code,
            }),
            Event::Assistant(assistant) => Self::Checked(assistant.try_into()?),
        })
    }
}

impl From<SettingsPatch> for wire::SettingsPatch {
    fn from(patch: SettingsPatch) -> Self {
        Self {
            output_mode: patch
                .output_mode
                .map(|mode| wire::OutputMode::from(mode) as i32),
            delivery_mode: patch
                .delivery_mode
                .map(|mode| wire::DeliveryMode::from(mode) as i32),
            silence_duration_ms: patch
                .silence_duration
                .map(|duration| duration.get().as_millis() as u64),
            auto_stop_ms: patch.auto_stop.map(|auto_stop| {
                auto_stop.map_or(0, |auto_stop| auto_stop.get().as_millis() as u64)
            }),
            microphone: patch
                .microphone
                .as_ref()
                .map(|microphone| microphone.as_str().to_owned()),
            hold_microphone: patch.hold_microphone,
            mute_sound: patch.mute_sound,
            return_sends: patch.return_sends,
            cleanup_enabled: patch.cleanup_enabled,
            cleanup_fillers: patch.cleanup_fillers,
            cleanup_backtrack: patch.cleanup_backtrack,
            cleanup_llm_enabled: patch.cleanup_llm_enabled,
            own_voice_only: patch.own_voice_only,
            vocabulary_enabled: patch.vocabulary_enabled,
            vocabulary_dir: patch
                .vocabulary_dir
                .map(|path| path.map_or_else(String::new, |path| path.as_str().to_owned())),
            history_enabled: patch.history_enabled,
            history_keep_audio: patch.history_keep_audio,
            transcription_language: patch
                .transcription_language
                .map(|language| language.as_str().to_owned()),
            transcription_audio_retention: patch
                .transcription_audio_retention
                .map(|retention| wire::AudioRetention::from(retention) as i32),
            transcription_call_alerts: patch.transcription_call_alerts,
            transcription_after_call: patch
                .transcription_after_call
                .map(|after_call| after_call.to_string()),
            stats_enabled: patch.stats_enabled,
            assistant_id: patch
                .assistant_id
                .map(|assistant_id| wire::AssistantId::from(assistant_id) as i32),
            assistant_models: encode_assistant_models(&patch.assistant_models),
            memory_enabled: patch.memory_enabled,
            prompts: patch.prompts.as_ref().map(wire::Prompts::from),
            application_overrides: patch
                .application_overrides
                .as_ref()
                .map(wire::ApplicationOverrides::from),
            aria_key: patch.aria_key.map(|key| wire::AriaKey::from(key) as i32),
            ask_shortcut: patch.ask_shortcut.map(wire::Shortcut::from),
            prompt_list_shortcut: patch.prompt_list_shortcut.map(wire::Shortcut::from),
            phone_submits: patch.phone_submits,
            stt_language: patch
                .stt_language
                .map(|language| language.as_str().to_owned()),
            tts_rate: patch.tts_rate.map(|rate| f64::from(rate.get())),
            provider_endpoint: patch.provider_endpoint.map(|provider| {
                provider.map_or_else(String::new, |provider| provider.endpoint().to_owned())
            }),
        }
    }
}

/// The devices a press can record on, and what it records on now.
pub(crate) fn microphones(
    devices: &[InputDevice],
    current: Option<CurrentMicrophone>,
) -> wire::ListMicrophonesResponse {
    use wire::list_microphones_response::Current;
    wire::ListMicrophonesResponse {
        microphones: devices
            .iter()
            .map(|device| wire::Microphone {
                id: device.id.to_string(),
                label: device.name.clone(),
            })
            .collect(),
        current: current.map(|current| match current {
            CurrentMicrophone::Device(id) => Current::DeviceId(id.to_string()),
            CurrentMicrophone::Phone => Current::Phone(wire::AttachedPhone {}),
        }),
    }
}

/// One chunk of a phone's PCM. A phone sends about a tenth of a second at a
/// time.
pub(crate) const MAX_PHONE_CHUNK_BYTES: usize = 64 * 1024;

/// `None` for a newer phone's message this build doesn't know.
impl TryFrom<wire::PhoneMicrophoneRequest> for Option<PhoneRequest> {
    type Error = ProtocolError;

    fn try_from(request: wire::PhoneMicrophoneRequest) -> Result<Self, Self::Error> {
        use wire::phone_microphone_request::Body;
        Ok(Some(match request.body {
            Some(Body::Offer(_)) => PhoneRequest::Offer,
            Some(Body::Audio(audio)) => PhoneRequest::Audio(phone_samples(&audio.chunk)?),
            Some(Body::Stopped(stopped)) => {
                PhoneRequest::Stopped(PhoneRecordingId::from(stopped.recording))
            }
            None => return Ok(None),
        }))
    }
}

/// Little-endian 16-bit PCM, as either phone stream sends it. The errors
/// name no length, which stays out of logs.
pub(crate) fn phone_samples(chunk: &[u8]) -> Result<Vec<i16>, ProtocolError> {
    if chunk.is_empty() {
        return Err(ProtocolError::EmptyAudio);
    }
    if chunk.len() > MAX_PHONE_CHUNK_BYTES {
        return Err(ProtocolError::AudioTooLarge);
    }
    let (samples, rest) = chunk.as_chunks();
    if !rest.is_empty() {
        return Err(ProtocolError::PartialSample);
    }
    Ok(samples.iter().copied().map(i16::from_le_bytes).collect())
}

impl From<PhoneCommand> for wire::PhoneMicrophoneCommand {
    fn from(command: PhoneCommand) -> Self {
        use wire::phone_microphone_command::Body;
        Self {
            body: Some(match command {
                PhoneCommand::Start(recording) => Body::Start(wire::PhoneMicrophoneStart {
                    recording: recording.into(),
                }),
                PhoneCommand::Stop(recording) => Body::Stop(wire::PhoneMicrophoneStop {
                    recording: recording.into(),
                }),
            }),
        }
    }
}

#[cfg(target_os = "macos")]
impl From<InputMethodCommand> for wire::AttachInputMethodResponse {
    fn from(command: InputMethodCommand) -> Self {
        use wire::attach_input_method_response::Command;
        Self {
            id: command.id,
            command: Some(match command.action {
                CompositionAction::Compose {
                    composition,
                    process,
                    text,
                } => Command::Compose(wire::ComposeText {
                    composition_id: composition,
                    process_id: process,
                    text,
                }),
                CompositionAction::End { composition, end } => Command::End(wire::EndComposition {
                    composition_id: composition,
                    end: match end {
                        CompositionEnd::Keep => wire::CompositionEnd::Keep,
                        CompositionEnd::Remove => wire::CompositionEnd::Remove,
                    } as i32,
                }),
            }),
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn composition_outcome(answer: &wire::AttachInputMethodRequest) -> CompositionOutcome {
    match answer.outcome() {
        wire::CompositionOutcome::Applied => CompositionOutcome::Applied,
        wire::CompositionOutcome::Refused => CompositionOutcome::Refused,
        wire::CompositionOutcome::Unconfirmed | wire::CompositionOutcome::Unspecified => {
            CompositionOutcome::Unconfirmed
        }
    }
}

impl From<&SettingsSnapshot> for wire::SettingsSnapshot {
    fn from(snapshot: &SettingsSnapshot) -> Self {
        Self {
            revision: snapshot.revision,
            settings: Some(wire::Settings {
                output_mode: wire::OutputMode::from(snapshot.settings.output_mode) as i32,
                delivery_mode: wire::DeliveryMode::from(snapshot.settings.delivery_mode) as i32,
                silence_duration_ms: snapshot.settings.silence_duration.get().as_millis() as u64,
                auto_stop_ms: snapshot
                    .settings
                    .auto_stop
                    .map(|auto_stop| auto_stop.get().as_millis() as u64),
                microphone: snapshot.settings.microphone.as_str().to_owned(),
                hold_microphone: snapshot.settings.hold_microphone,
                mute_sound: snapshot.settings.mute_sound,
                return_sends: snapshot.settings.return_sends,
                cleanup_enabled: snapshot.settings.cleanup_enabled,
                cleanup_fillers: snapshot.settings.cleanup_fillers,
                cleanup_backtrack: snapshot.settings.cleanup_backtrack,
                cleanup_llm_enabled: snapshot.settings.cleanup_llm_enabled,
                own_voice_only: snapshot.settings.own_voice_only,
                vocabulary_enabled: snapshot.settings.vocabulary_enabled,
                vocabulary_dir: snapshot
                    .settings
                    .vocabulary_dir
                    .as_ref()
                    .map(|path| path.as_str().to_owned()),
                history_enabled: snapshot.settings.history_enabled,
                history_keep_audio: snapshot.settings.history_keep_audio,
                transcription_language: snapshot
                    .settings
                    .transcription_language
                    .as_str()
                    .to_owned(),
                transcription_audio_retention: wire::AudioRetention::from(
                    snapshot.settings.transcription_audio_retention,
                ) as i32,
                transcription_call_alerts: snapshot.settings.transcription_call_alerts,
                transcription_after_call: snapshot.settings.transcription_after_call.to_string(),
                stats_enabled: snapshot.settings.stats_enabled,
                assistant_id: snapshot
                    .settings
                    .assistant_id
                    .map(|assistant_id| wire::AssistantId::from(assistant_id) as i32),
                assistant_models: encode_assistant_models(&snapshot.settings.assistant_models),
                memory_enabled: snapshot.settings.memory_enabled,
                prompts: Some((&snapshot.settings.prompts).into()),
                application_overrides: Some((&snapshot.settings.application_overrides).into()),
                aria_key: wire::AriaKey::from(snapshot.settings.aria_key) as i32,
                ask_shortcut: Some(snapshot.settings.ask_shortcut.into()),
                prompt_list_shortcut: Some(snapshot.settings.prompt_list_shortcut.into()),
                phone_submits: snapshot.settings.phone_submits,
                stt_language: snapshot.settings.stt_language.as_str().to_owned(),
                tts_rate: f64::from(snapshot.settings.tts_rate.get()),
                provider_endpoint: snapshot
                    .settings
                    .provider_endpoint
                    .as_ref()
                    .map(|provider| provider.endpoint().to_owned()),
            }),
            streaming_unavailable: snapshot
                .streaming_unavailable
                .iter()
                .map(|entry| wire::StreamingUnavailableOutput {
                    output_mode: wire::OutputMode::from(entry.output_mode) as i32,
                    reason: wire::StreamingUnavailable::from(entry.reason) as i32,
                })
                .collect(),
            assistant_in_use: wire::AssistantId::from(snapshot.settings.resolve_assistant_id())
                as i32,
            assistant_name: snapshot
                .settings
                .assistant_id
                .map(AssistantId::display_name)
                .unwrap_or_default()
                .to_owned(),
            transcripts_dir: snapshot.transcripts_dir.display().to_string(),
        }
    }
}

impl From<StopMode> for wire::StopMode {
    fn from(mode: StopMode) -> Self {
        match mode {
            StopMode::OnSilence => Self::OnSilence,
            StopMode::Manual => Self::Manual,
        }
    }
}

impl WireEnum for wire::StopMode {
    type Domain = StopMode;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::OnSilence => Some(StopMode::OnSilence),
            Self::Manual => Some(StopMode::Manual),
            Self::Unspecified => None,
        }
    }
}

impl TryFrom<wire::SettingsPatch> for SettingsPatch {
    type Error = ProtocolError;

    fn try_from(patch: wire::SettingsPatch) -> Result<Self, Self::Error> {
        Ok(Self {
            output_mode: patch
                .output_mode
                .map(|value| decode_enum::<wire::OutputMode>(value, "output mode"))
                .transpose()?,
            delivery_mode: patch
                .delivery_mode
                .map(|value| decode_enum::<wire::DeliveryMode>(value, "delivery mode"))
                .transpose()?,
            silence_duration: patch
                .silence_duration_ms
                .map(|milliseconds| SilenceDuration::new(Duration::from_millis(milliseconds)))
                .transpose()?,
            auto_stop: patch
                .auto_stop_ms
                .map(|milliseconds| match milliseconds {
                    0 => Ok(None),
                    _ => AutoStop::new(Duration::from_millis(milliseconds)).map(Some),
                })
                .transpose()?,
            microphone: patch.microphone.as_deref().map(str::parse).transpose()?,
            hold_microphone: patch.hold_microphone,
            mute_sound: patch.mute_sound,
            return_sends: patch.return_sends,
            cleanup_enabled: patch.cleanup_enabled,
            cleanup_fillers: patch.cleanup_fillers,
            cleanup_backtrack: patch.cleanup_backtrack,
            cleanup_llm_enabled: patch.cleanup_llm_enabled,
            own_voice_only: patch.own_voice_only,
            vocabulary_enabled: patch.vocabulary_enabled,
            vocabulary_dir: patch
                .vocabulary_dir
                .map(|path| {
                    if path.is_empty() {
                        Ok(None)
                    } else {
                        aria_settings::Directory::new(path.into()).map(Some)
                    }
                })
                .transpose()?,
            history_enabled: patch.history_enabled,
            history_keep_audio: patch.history_keep_audio,
            transcription_language: patch
                .transcription_language
                .as_deref()
                .map(str::parse)
                .transpose()?,
            transcription_audio_retention: patch
                .transcription_audio_retention
                .map(|value| decode_enum::<wire::AudioRetention>(value, "audio retention"))
                .transpose()?,
            transcription_call_alerts: patch.transcription_call_alerts,
            transcription_after_call: patch
                .transcription_after_call
                .as_deref()
                .map(str::parse)
                .transpose()?,
            stats_enabled: patch.stats_enabled,
            assistant_id: patch
                .assistant_id
                .map(|value| decode_enum::<wire::AssistantId>(value, "assistant_id"))
                .transpose()?,
            assistant_models: decode_assistant_models(patch.assistant_models)?,
            memory_enabled: patch.memory_enabled,
            prompts: patch.prompts.map(Prompts::try_from).transpose()?,
            application_overrides: patch
                .application_overrides
                .map(ApplicationOverridesPatch::try_from)
                .transpose()?,
            aria_key: patch
                .aria_key
                .map(|value| decode_enum::<wire::AriaKey>(value, "hotkey key"))
                .transpose()?,
            ask_shortcut: patch
                .ask_shortcut
                .map(Option::<Shortcut>::try_from)
                .transpose()?,
            prompt_list_shortcut: patch
                .prompt_list_shortcut
                .map(Option::<Shortcut>::try_from)
                .transpose()?,
            phone_submits: patch.phone_submits,
            stt_language: patch.stt_language.as_deref().map(str::parse).transpose()?,
            tts_rate: patch
                .tts_rate
                .map(|rate| {
                    SpeakingRate::new(rate as f32).map_err(ProtocolError::InvalidSpeakingRate)
                })
                .transpose()?,
            provider_endpoint: patch
                .provider_endpoint
                .map(|endpoint| {
                    if endpoint.is_empty() {
                        Ok(None)
                    } else {
                        LocalProvider::new(&endpoint).map(Some)
                    }
                })
                .transpose()?,
        })
    }
}

impl From<&ApplicationOverrides> for wire::ApplicationOverrides {
    fn from(overrides: &ApplicationOverrides) -> Self {
        Self {
            entries: overrides
                .iter()
                .map(|(id, entry)| wire::ApplicationOverride {
                    application_id: id.as_str().to_owned(),
                    overrides: Some(entry.overrides.into()),
                    excluded: entry.excluded,
                    call_alerts: match entry.call_alerts {
                        None => wire::ApplicationCallAlerts::Follow,
                        Some(true) => wire::ApplicationCallAlerts::On,
                        Some(false) => wire::ApplicationCallAlerts::Off,
                    } as i32,
                })
                .collect(),
        }
    }
}

impl From<&ApplicationOverridesPatch> for wire::ApplicationOverrides {
    fn from(patch: &ApplicationOverridesPatch) -> Self {
        let mut overrides = Self::from(&patch.overrides);
        for entry in &mut overrides.entries {
            if patch
                .keeps_call_alerts
                .contains(entry.application_id.as_str())
            {
                entry.set_call_alerts(wire::ApplicationCallAlerts::Unspecified);
            }
        }
        overrides
    }
}

impl TryFrom<wire::ApplicationOverrides> for ApplicationOverridesPatch {
    type Error = ProtocolError;

    fn try_from(overrides: wire::ApplicationOverrides) -> Result<Self, Self::Error> {
        let keeps_call_alerts = overrides
            .entries
            .iter()
            .filter(|entry| entry.call_alerts() == wire::ApplicationCallAlerts::Unspecified)
            .map(|entry| ApplicationId::new(entry.application_id.clone()))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            overrides: overrides.try_into()?,
            keeps_call_alerts,
        })
    }
}

impl TryFrom<wire::ApplicationOverrides> for ApplicationOverrides {
    type Error = ProtocolError;

    fn try_from(overrides: wire::ApplicationOverrides) -> Result<Self, Self::Error> {
        let entries = overrides
            .entries
            .into_iter()
            .map(|entry| {
                let overrides = entry
                    .overrides
                    .ok_or(ProtocolError::MissingBody("dictation overrides"))?
                    .try_into()?;
                let application_override = ApplicationOverride {
                    excluded: entry.excluded,
                    call_alerts: match wire::ApplicationCallAlerts::try_from(entry.call_alerts) {
                        Ok(
                            wire::ApplicationCallAlerts::Follow
                            | wire::ApplicationCallAlerts::Unspecified,
                        ) => None,
                        Ok(wire::ApplicationCallAlerts::On) => Some(true),
                        Ok(wire::ApplicationCallAlerts::Off) => Some(false),
                        Err(_) => {
                            return Err(ProtocolError::InvalidEnum {
                                field: "call alerts",
                                value: entry.call_alerts,
                            });
                        }
                    },
                    overrides,
                };
                Ok((
                    ApplicationId::new(entry.application_id)?,
                    application_override,
                ))
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        Ok(Self::new(entries)?)
    }
}

impl From<DictationOverrides> for wire::DictationOverrides {
    fn from(overrides: DictationOverrides) -> Self {
        let DictationOverrides {
            output_mode,
            delivery_mode,
        } = overrides;
        Self {
            output_mode: output_mode.map(|mode| wire::OutputMode::from(mode) as i32),
            delivery_mode: delivery_mode.map(|mode| wire::DeliveryMode::from(mode) as i32),
        }
    }
}

impl TryFrom<wire::DictationOverrides> for DictationOverrides {
    type Error = ProtocolError;

    fn try_from(overrides: wire::DictationOverrides) -> Result<Self, Self::Error> {
        let wire::DictationOverrides {
            output_mode,
            delivery_mode,
        } = overrides;
        Ok(Self {
            output_mode: output_mode
                .map(|value| decode_enum::<wire::OutputMode>(value, "output mode"))
                .transpose()?,
            delivery_mode: delivery_mode
                .map(|value| decode_enum::<wire::DeliveryMode>(value, "delivery mode"))
                .transpose()?,
        })
    }
}

impl From<ChatTarget> for wire::ResolveChatTargetResponse {
    fn from(target: ChatTarget) -> Self {
        Self {
            workdir: target.workdir.to_string_lossy().into_owned(),
            assistant_id: wire::AssistantId::from(target.assistant_id) as i32,
        }
    }
}

impl TryFrom<wire::ResolveChatTargetResponse> for ChatTarget {
    type Error = ProtocolError;

    fn try_from(response: wire::ResolveChatTargetResponse) -> Result<Self, Self::Error> {
        if response.workdir.is_empty() {
            return Err(ProtocolError::MissingBody("assistant working directory"));
        }
        Ok(Self {
            workdir: response.workdir.into(),
            assistant_id: decode_enum::<wire::AssistantId>(response.assistant_id, "assistant_id")?,
        })
    }
}

impl TryFrom<wire::Chord> for Chord {
    type Error = ProtocolError;

    fn try_from(chord: wire::Chord) -> Result<Self, Self::Error> {
        let key_code = u16::try_from(chord.key_code)
            .map_err(|_too_wide| ProtocolError::ChordKeyCode(chord.key_code))?;
        Ok(Self::new(
            key_code,
            Modifiers {
                control: chord.control,
                option: chord.option,
                shift: chord.shift,
                command: chord.command,
            },
        )?)
    }
}

impl From<Chord> for wire::Chord {
    fn from(chord: Chord) -> Self {
        let modifiers = chord.modifiers();
        Self {
            key_code: u32::from(chord.key_code()),
            control: modifiers.control,
            option: modifiers.option,
            shift: modifiers.shift,
            command: modifiers.command,
        }
    }
}

impl TryFrom<wire::Shortcut> for Option<Shortcut> {
    type Error = ProtocolError;

    fn try_from(hotkey: wire::Shortcut) -> Result<Self, Self::Error> {
        use wire::shortcut::Binding;
        match hotkey.binding {
            None => Ok(None),
            Some(Binding::Chord(chord)) => Chord::try_from(chord).map(Shortcut::Chord).map(Some),
            Some(Binding::Combo(combo)) => {
                decode_enum::<wire::ShortcutCombo>(combo, "hotkey combo")
                    .map(Shortcut::Combo)
                    .map(Some)
            }
        }
    }
}

impl From<Option<Shortcut>> for wire::Shortcut {
    fn from(hotkey: Option<Shortcut>) -> Self {
        use wire::shortcut::Binding;
        Self {
            binding: hotkey.map(|hotkey| match hotkey {
                Shortcut::Chord(chord) => Binding::Chord(chord.into()),
                Shortcut::Combo(combo) => Binding::Combo(wire::ShortcutCombo::from(combo).into()),
            }),
        }
    }
}

impl TryFrom<wire::Prompts> for Prompts {
    type Error = ProtocolError;

    fn try_from(prompts: wire::Prompts) -> Result<Self, Self::Error> {
        let entries = prompts
            .entries
            .into_iter()
            .map(Prompt::try_from)
            .collect::<Result<_, _>>()?;
        Ok(Self::new(entries)?)
    }
}

impl From<&Prompts> for wire::Prompts {
    fn from(prompts: &Prompts) -> Self {
        Self {
            entries: prompts.entries().iter().map(wire::Prompt::from).collect(),
        }
    }
}

impl TryFrom<wire::Prompt> for Prompt {
    type Error = ProtocolError;

    fn try_from(prompt: wire::Prompt) -> Result<Self, Self::Error> {
        let chord = prompt.chord.map(Chord::try_from).transpose()?;
        Ok(Self::new(
            PromptId::new(prompt.id)?,
            prompt.name,
            decode_enum::<wire::PromptKind>(prompt.kind, "prompt kind")?,
            prompt.file.into(),
            prompt.enabled,
            chord,
        )?)
    }
}

impl From<&Prompt> for wire::Prompt {
    fn from(prompt: &Prompt) -> Self {
        Self {
            id: prompt.id().as_str().to_owned(),
            name: prompt.name().to_owned(),
            kind: wire::PromptKind::from(prompt.kind()) as i32,
            file: prompt.file().to_string_lossy().into_owned(),
            enabled: prompt.enabled(),
            chord: prompt.chord().map(wire::Chord::from),
        }
    }
}

impl From<PromptKind> for wire::PromptKind {
    fn from(kind: PromptKind) -> Self {
        match kind {
            PromptKind::Rewrite => Self::Rewrite,
            PromptKind::Compose => Self::Compose,
        }
    }
}

impl WireEnum for wire::PromptKind {
    type Domain = PromptKind;

    fn into_domain(self) -> Option<Self::Domain> {
        match self {
            Self::Rewrite => Some(PromptKind::Rewrite),
            Self::Compose => Some(PromptKind::Compose),
            Self::Unspecified => None,
        }
    }
}

fn decode_enum<E>(value: i32, field: &'static str) -> Result<E::Domain, ProtocolError>
where
    E: WireEnum,
{
    E::try_from(value)
        .ok()
        .and_then(WireEnum::into_domain)
        .ok_or(ProtocolError::InvalidEnum { field, value })
}

/// Unspecified is the honest code for a press that typed nothing.
fn delivery_outcome_code(delivered: Option<DeliveryOutcome>) -> wire::DeliveryOutcome {
    match delivered {
        None => wire::DeliveryOutcome::Unspecified,
        Some(DeliveryOutcome::Inserted) => wire::DeliveryOutcome::Inserted,
        Some(DeliveryOutcome::Copied) => wire::DeliveryOutcome::Copied,
        Some(DeliveryOutcome::InHistory) => wire::DeliveryOutcome::InHistory,
        Some(DeliveryOutcome::NotTyped) => wire::DeliveryOutcome::NotTyped,
    }
}

/// An unknown code reads as no outcome: a newer daemon may add one, and a
/// pill that says nothing beats one that fails the whole event.
fn delivery_outcome(code: i32) -> Option<DeliveryOutcome> {
    match wire::DeliveryOutcome::try_from(code) {
        Ok(wire::DeliveryOutcome::Inserted) => Some(DeliveryOutcome::Inserted),
        Ok(wire::DeliveryOutcome::Copied) => Some(DeliveryOutcome::Copied),
        Ok(wire::DeliveryOutcome::InHistory) => Some(DeliveryOutcome::InHistory),
        Ok(wire::DeliveryOutcome::NotTyped) => Some(DeliveryOutcome::NotTyped),
        Ok(wire::DeliveryOutcome::Unspecified) | Err(..) => None,
    }
}

impl From<RecordingDevice> for wire::RecordingDevice {
    fn from(device: RecordingDevice) -> Self {
        match device {
            RecordingDevice::Phone => Self::Phone,
            RecordingDevice::Watch => Self::Watch,
        }
    }
}

/// The device a remote recording names, or `None` for one left unspecified
/// or unknown to this daemon.
pub(crate) fn recording_device(code: i32) -> Option<RecordingDevice> {
    match wire::RecordingDevice::try_from(code) {
        Ok(wire::RecordingDevice::Phone) => Some(RecordingDevice::Phone),
        Ok(wire::RecordingDevice::Watch) => Some(RecordingDevice::Watch),
        Ok(wire::RecordingDevice::Unspecified) | Err(..) => None,
    }
}

impl From<DictationStage> for wire::DictationEvent {
    fn from(stage: DictationStage) -> Self {
        let mut text = String::new();
        let mut recording = 0;
        let mut outcome = wire::DeliveryOutcome::Unspecified;
        let mut words = 0;
        let mut speaker = String::new();
        let mut heard = wire::HeardSpeaker::Unspecified;
        let mut delivery_mode = wire::DeliveryMode::Unspecified;
        let mut transcript_route = wire::TranscriptRoute::Unspecified;
        let mut microphone = None;
        let mut vocabulary_readiness = wire::VocabularyReadiness::Unspecified;
        let mut loudness_code = wire::Loudness::Unspecified;
        let (code, error) = match stage {
            DictationStage::Recording {
                id,
                // Only this daemon's own cues read it. Clients learn a remote
                // device from CAPTURING.
                origin: _,
                delivery,
                route,
            } => {
                recording = id.0;
                delivery_mode = wire::DeliveryMode::from(delivery);
                transcript_route = wire::TranscriptRoute::from(route);
                (wire::DictationStage::Recording, 0)
            }
            DictationStage::Capturing {
                id,
                microphone: captured,
            } => {
                use wire::dictation_event::Microphone;
                recording = id.0;
                microphone = match captured {
                    CapturedMicrophone::Device { id } => {
                        Some(Microphone::Device(wire::MicrophoneDevice {
                            id: id.to_string(),
                        }))
                    }
                    // The daemon pushes in only the attached phone's audio.
                    CapturedMicrophone::Pushed => Some(Microphone::Phone(wire::AttachedPhone {})),
                    CapturedMicrophone::Prerecorded => None,
                    CapturedMicrophone::Remote(device) => {
                        Some(Microphone::Remote(wire::RemoteRecording {
                            device: wire::RecordingDevice::from(device) as i32,
                        }))
                    }
                };
                (wire::DictationStage::Capturing, 0)
            }
            DictationStage::Vocabulary { id, readiness } => {
                recording = id.0;
                vocabulary_readiness = wire::VocabularyReadiness::from(readiness);
                (wire::DictationStage::Vocabulary, 0)
            }
            DictationStage::Loudness { id, loudness } => {
                recording = id.0;
                loudness_code = wire::Loudness::from(loudness);
                (wire::DictationStage::Loudness, 0)
            }
            DictationStage::Transcribing => (wire::DictationStage::Transcribing, 0),
            DictationStage::Delivering => (wire::DictationStage::Delivering, 0),
            DictationStage::Delivered {
                outcome: delivered,
                words: count,
            } => {
                outcome = delivery_outcome_code(delivered);
                words = count;
                (wire::DictationStage::Delivered, 0)
            }
            DictationStage::Cancelled => (wire::DictationStage::Cancelled, 0),
            DictationStage::Failed(code) => {
                (wire::DictationStage::Failed, error_code_to_wire(code))
            }
            DictationStage::SegmentTranscribed {
                text: segment,
                speaker: heard_in,
            } => {
                text = segment.to_string();
                speaker = wire_speaker_name(heard_in);
                (wire::DictationStage::SegmentTranscribed, 0)
            }
            DictationStage::SegmentDelivered => (wire::DictationStage::SegmentDelivered, 0),
            DictationStage::SegmentQueued => (wire::DictationStage::SegmentQueued, 0),
            DictationStage::ReturnDropped => (wire::DictationStage::ReturnDropped, 0),
            DictationStage::Undone { id } => {
                recording = id.0;
                (wire::DictationStage::Undone, 0)
            }
            DictationStage::UndoRefused { id } => {
                recording = id.0;
                (wire::DictationStage::UndoRefused, 0)
            }
            DictationStage::SpeakerChanged(voice) => {
                heard = match voice {
                    HeardSpeaker::Undecided => wire::HeardSpeaker::Undecided,
                    HeardSpeaker::Typed(name) => {
                        speaker = wire_speaker_name(name);
                        wire::HeardSpeaker::Typed
                    }
                    HeardSpeaker::KeptOut => wire::HeardSpeaker::KeptOut,
                };
                (wire::DictationStage::SpeakerChanged, 0)
            }
        };
        Self {
            stage: code as i32,
            text,
            error_code: error,
            recording_id: recording,
            outcome: outcome as i32,
            word_count: words,
            speaker_name: speaker,
            heard: heard as i32,
            delivery_mode: delivery_mode as i32,
            route: transcript_route as i32,
            microphone,
            readiness: vocabulary_readiness as i32,
            loudness: loudness_code as i32,
        }
    }
}

impl TryFrom<&wire::DictationEvent> for DictationStage {
    type Error = ProtocolError;

    fn try_from(event: &wire::DictationEvent) -> Result<Self, Self::Error> {
        match wire::DictationStage::try_from(event.stage) {
            Ok(wire::DictationStage::Recording) => Ok(Self::Recording {
                id: RecordingId(event.recording_id),
                // The wire doesn't carry it; a client plays no cues.
                origin: RecordingOrigin::Local,
                delivery: decode_enum::<wire::DeliveryMode>(event.delivery_mode, "delivery mode")?,
                route: decode_enum::<wire::TranscriptRoute>(event.route, "transcript route")?,
            }),
            Ok(wire::DictationStage::Capturing) => {
                use wire::dictation_event::Microphone;
                Ok(Self::Capturing {
                    id: RecordingId(event.recording_id),
                    microphone: match &event.microphone {
                        Some(Microphone::Device(device)) => CapturedMicrophone::Device {
                            id: InputDeviceId::new(device.id.as_str()),
                        },
                        Some(Microphone::Phone(_)) => CapturedMicrophone::Pushed,
                        // A device only a newer daemon names goes unnamed.
                        Some(Microphone::Remote(remote)) => {
                            CapturedMicrophone::remote(recording_device(remote.device))
                        }
                        None => CapturedMicrophone::Prerecorded,
                    },
                })
            }
            Ok(wire::DictationStage::Vocabulary) => Ok(Self::Vocabulary {
                id: RecordingId(event.recording_id),
                readiness: decode_enum::<wire::VocabularyReadiness>(event.readiness, "readiness")?,
            }),
            Ok(wire::DictationStage::Loudness) => Ok(Self::Loudness {
                id: RecordingId(event.recording_id),
                loudness: decode_enum::<wire::Loudness>(event.loudness, "loudness")?,
            }),
            Ok(wire::DictationStage::Transcribing) => Ok(Self::Transcribing),
            Ok(wire::DictationStage::Delivering) => Ok(Self::Delivering),
            Ok(wire::DictationStage::SegmentTranscribed) => Ok(Self::SegmentTranscribed {
                text: Arc::from(event.text.as_str()),
                speaker: optional_speaker_name(&event.speaker_name)?,
            }),
            Ok(wire::DictationStage::SegmentDelivered) => Ok(Self::SegmentDelivered),
            Ok(wire::DictationStage::SegmentQueued) => Ok(Self::SegmentQueued),
            Ok(wire::DictationStage::ReturnDropped) => Ok(Self::ReturnDropped),
            Ok(wire::DictationStage::Undone) => Ok(Self::Undone {
                id: RecordingId(event.recording_id),
            }),
            Ok(wire::DictationStage::UndoRefused) => Ok(Self::UndoRefused {
                id: RecordingId(event.recording_id),
            }),
            Ok(wire::DictationStage::SpeakerChanged) => {
                match wire::HeardSpeaker::try_from(event.heard) {
                    Ok(wire::HeardSpeaker::Undecided) => {
                        Ok(Self::SpeakerChanged(HeardSpeaker::Undecided))
                    }
                    Ok(wire::HeardSpeaker::Typed) => Ok(Self::SpeakerChanged(HeardSpeaker::Typed(
                        optional_speaker_name(&event.speaker_name)?,
                    ))),
                    Ok(wire::HeardSpeaker::KeptOut) => {
                        Ok(Self::SpeakerChanged(HeardSpeaker::KeptOut))
                    }
                    Ok(wire::HeardSpeaker::Unspecified) | Err(..) => {
                        Err(ProtocolError::InvalidEnum {
                            field: "heard",
                            value: event.heard,
                        })
                    }
                }
            }
            Ok(wire::DictationStage::Delivered) => Ok(Self::Delivered {
                outcome: delivery_outcome(event.outcome),
                words: event.word_count,
            }),
            Ok(wire::DictationStage::Cancelled) => Ok(Self::Cancelled),
            // 0 is rejected rather than kept as Unknown(0): unknown codes
            // must round-trip, but UNSPECIFIED must never re-enter the wire.
            Ok(wire::DictationStage::Failed) => match error_code_from_wire(event.error_code) {
                Ok(code) => Ok(Self::Failed(code)),
                Err(error) => Err(error),
            },
            Ok(wire::DictationStage::Unspecified) | Err(..) => Err(ProtocolError::InvalidEnum {
                field: "stage",
                value: event.stage,
            }),
        }
    }
}

pub(crate) fn error_code_to_wire(code: RpcErrorCode) -> i32 {
    let encoded = match code {
        RpcErrorCode::InvalidRequest => wire::ErrorCode::InvalidRequest,
        RpcErrorCode::Busy => wire::ErrorCode::Busy,
        RpcErrorCode::Internal => wire::ErrorCode::Internal,
        RpcErrorCode::Cancelled => wire::ErrorCode::Cancelled,
        RpcErrorCode::Unauthenticated => wire::ErrorCode::Unauthenticated,
        RpcErrorCode::Unsupported => wire::ErrorCode::Unsupported,
        RpcErrorCode::ShuttingDown => wire::ErrorCode::ShuttingDown,
        RpcErrorCode::PayloadTooLarge => wire::ErrorCode::PayloadTooLarge,
        RpcErrorCode::PermissionDenied => wire::ErrorCode::PermissionDenied,
        RpcErrorCode::DurabilityUnconfirmed => wire::ErrorCode::DurabilityUnconfirmed,
        RpcErrorCode::SettingsInvalid => wire::ErrorCode::SettingsInvalid,
        RpcErrorCode::OverallTimeout => wire::ErrorCode::OverallTimeout,
        RpcErrorCode::RecordingTimeout => wire::ErrorCode::RecordingTimeout,
        RpcErrorCode::DeliveryTimeout => wire::ErrorCode::DeliveryTimeout,
        RpcErrorCode::CaptureFailed => wire::ErrorCode::CaptureFailed,
        RpcErrorCode::NoSpeech => wire::ErrorCode::NoSpeech,
        RpcErrorCode::TranscriptionFailed => wire::ErrorCode::TranscriptionFailed,
        RpcErrorCode::DeliveryFailed => wire::ErrorCode::DeliveryFailed,
        RpcErrorCode::DeliveryTargetChanged => wire::ErrorCode::DeliveryTargetChanged,
        RpcErrorCode::DeliveryInterrupted => wire::ErrorCode::DeliveryInterrupted,
        RpcErrorCode::ApplicationExcluded => wire::ErrorCode::ApplicationExcluded,
        RpcErrorCode::NoTextField => wire::ErrorCode::NoTextField,
        RpcErrorCode::SpeechModelUnavailable => wire::ErrorCode::SpeechModelUnavailable,
        RpcErrorCode::TranscriptionIncomplete => wire::ErrorCode::TranscriptionIncomplete,
        RpcErrorCode::SynthesisFailed => wire::ErrorCode::SynthesisFailed,
        RpcErrorCode::PlaybackFailed => wire::ErrorCode::PlaybackFailed,
        RpcErrorCode::SpeechTimeout => wire::ErrorCode::SpeechTimeout,
        RpcErrorCode::VoiceUnavailable => wire::ErrorCode::VoiceUnavailable,
        RpcErrorCode::AssistantUnavailable => wire::ErrorCode::AssistantUnavailable,
        RpcErrorCode::AssistantFailed => wire::ErrorCode::AssistantFailed,
        RpcErrorCode::AssistantTimeout => wire::ErrorCode::AssistantTimeout,
        RpcErrorCode::AssistantSignedOut => wire::ErrorCode::AssistantSignedOut,
        RpcErrorCode::PromptUnreadable => wire::ErrorCode::PromptUnreadable,
        RpcErrorCode::PromptMissing => wire::ErrorCode::PromptMissing,
        RpcErrorCode::PromptsFull => wire::ErrorCode::PromptsFull,
        RpcErrorCode::PromptWriteFailed => wire::ErrorCode::PromptWriteFailed,
        RpcErrorCode::ChatNameTaken => wire::ErrorCode::ChatNameTaken,
        RpcErrorCode::PromptChanged => wire::ErrorCode::PromptChanged,
        RpcErrorCode::AssistantChanged => wire::ErrorCode::AssistantChanged,
        RpcErrorCode::SpeakerModelMissing => wire::ErrorCode::SpeakerModelMissing,
        RpcErrorCode::SpeakerAlreadyEnrolled => wire::ErrorCode::SpeakerAlreadyEnrolled,
        RpcErrorCode::SpeakerNotEnrolled => wire::ErrorCode::SpeakerNotEnrolled,
        RpcErrorCode::SpeakerInconsistentSamples => wire::ErrorCode::SpeakerInconsistentSamples,
        RpcErrorCode::SpeakerProfileWriteFailed => wire::ErrorCode::SpeakerProfileWriteFailed,
        RpcErrorCode::SpeakerNoSpeech => wire::ErrorCode::SpeakerNoSpeech,
        RpcErrorCode::SystemTranscriptionUnsupportedOs => {
            wire::ErrorCode::SystemTranscriptionUnsupportedOs
        }
        RpcErrorCode::SystemTranscriptionPermissionDenied => {
            wire::ErrorCode::SystemTranscriptionPermissionDenied
        }
        RpcErrorCode::SystemTranscriptionCaptureFailed => {
            wire::ErrorCode::SystemTranscriptionCaptureFailed
        }
        RpcErrorCode::UnsavedTranscriptMissing => wire::ErrorCode::UnsavedTranscriptMissing,
        RpcErrorCode::SessionChanged => wire::ErrorCode::SessionChanged,
        RpcErrorCode::HistoryMissing => wire::ErrorCode::HistoryMissing,
        RpcErrorCode::HistoryAudioUnavailable => wire::ErrorCode::HistoryAudioUnavailable,
        RpcErrorCode::HistoryUnavailable => wire::ErrorCode::HistoryUnavailable,
        RpcErrorCode::HistoryProjectUnavailable => wire::ErrorCode::HistoryProjectUnavailable,
        RpcErrorCode::HistoryEntryEmpty => wire::ErrorCode::HistoryEntryEmpty,
        RpcErrorCode::HistoryTranscriptUnreadable => wire::ErrorCode::HistoryTranscriptUnreadable,
        RpcErrorCode::HistoryFull => wire::ErrorCode::HistoryFull,
        RpcErrorCode::HistoryChanged => wire::ErrorCode::HistoryChanged,
        RpcErrorCode::StatsUnavailable => wire::ErrorCode::StatsUnavailable,
        RpcErrorCode::Unknown(value) => return value,
    };
    encoded as i32
}

pub(crate) fn error_code_from_wire(code: i32) -> Result<RpcErrorCode, ProtocolError> {
    let decoded = match wire::ErrorCode::try_from(code) {
        Ok(wire::ErrorCode::InvalidRequest) => RpcErrorCode::InvalidRequest,
        Ok(wire::ErrorCode::Busy) => RpcErrorCode::Busy,
        Ok(wire::ErrorCode::Internal) => RpcErrorCode::Internal,
        Ok(wire::ErrorCode::Cancelled) => RpcErrorCode::Cancelled,
        Ok(wire::ErrorCode::Unauthenticated) => RpcErrorCode::Unauthenticated,
        Ok(wire::ErrorCode::Unsupported) => RpcErrorCode::Unsupported,
        Ok(wire::ErrorCode::ShuttingDown) => RpcErrorCode::ShuttingDown,
        Ok(wire::ErrorCode::PayloadTooLarge) => RpcErrorCode::PayloadTooLarge,
        Ok(wire::ErrorCode::PermissionDenied) => RpcErrorCode::PermissionDenied,
        Ok(wire::ErrorCode::DurabilityUnconfirmed) => RpcErrorCode::DurabilityUnconfirmed,
        Ok(wire::ErrorCode::SettingsInvalid) => RpcErrorCode::SettingsInvalid,
        Ok(wire::ErrorCode::OverallTimeout) => RpcErrorCode::OverallTimeout,
        Ok(wire::ErrorCode::RecordingTimeout) => RpcErrorCode::RecordingTimeout,
        Ok(wire::ErrorCode::DeliveryTimeout) => RpcErrorCode::DeliveryTimeout,
        Ok(wire::ErrorCode::CaptureFailed) => RpcErrorCode::CaptureFailed,
        Ok(wire::ErrorCode::NoSpeech) => RpcErrorCode::NoSpeech,
        Ok(wire::ErrorCode::TranscriptionFailed) => RpcErrorCode::TranscriptionFailed,
        Ok(wire::ErrorCode::DeliveryFailed) => RpcErrorCode::DeliveryFailed,
        Ok(wire::ErrorCode::DeliveryTargetChanged) => RpcErrorCode::DeliveryTargetChanged,
        Ok(wire::ErrorCode::DeliveryInterrupted) => RpcErrorCode::DeliveryInterrupted,
        Ok(wire::ErrorCode::ApplicationExcluded) => RpcErrorCode::ApplicationExcluded,
        Ok(wire::ErrorCode::NoTextField) => RpcErrorCode::NoTextField,
        Ok(wire::ErrorCode::SpeechModelUnavailable) => RpcErrorCode::SpeechModelUnavailable,
        Ok(wire::ErrorCode::TranscriptionIncomplete) => RpcErrorCode::TranscriptionIncomplete,
        Ok(wire::ErrorCode::SynthesisFailed) => RpcErrorCode::SynthesisFailed,
        Ok(wire::ErrorCode::PlaybackFailed) => RpcErrorCode::PlaybackFailed,
        Ok(wire::ErrorCode::SpeechTimeout) => RpcErrorCode::SpeechTimeout,
        Ok(wire::ErrorCode::VoiceUnavailable) => RpcErrorCode::VoiceUnavailable,
        Ok(wire::ErrorCode::AssistantUnavailable) => RpcErrorCode::AssistantUnavailable,
        Ok(wire::ErrorCode::AssistantFailed) => RpcErrorCode::AssistantFailed,
        Ok(wire::ErrorCode::AssistantTimeout) => RpcErrorCode::AssistantTimeout,
        Ok(wire::ErrorCode::AssistantSignedOut) => RpcErrorCode::AssistantSignedOut,
        Ok(wire::ErrorCode::PromptUnreadable) => RpcErrorCode::PromptUnreadable,
        Ok(wire::ErrorCode::PromptMissing) => RpcErrorCode::PromptMissing,
        Ok(wire::ErrorCode::PromptsFull) => RpcErrorCode::PromptsFull,
        Ok(wire::ErrorCode::PromptWriteFailed) => RpcErrorCode::PromptWriteFailed,
        Ok(wire::ErrorCode::ChatNameTaken) => RpcErrorCode::ChatNameTaken,
        Ok(wire::ErrorCode::PromptChanged) => RpcErrorCode::PromptChanged,
        Ok(wire::ErrorCode::AssistantChanged) => RpcErrorCode::AssistantChanged,
        Ok(wire::ErrorCode::SpeakerModelMissing) => RpcErrorCode::SpeakerModelMissing,
        Ok(wire::ErrorCode::SpeakerAlreadyEnrolled) => RpcErrorCode::SpeakerAlreadyEnrolled,
        Ok(wire::ErrorCode::SpeakerNotEnrolled) => RpcErrorCode::SpeakerNotEnrolled,
        Ok(wire::ErrorCode::SpeakerInconsistentSamples) => RpcErrorCode::SpeakerInconsistentSamples,
        Ok(wire::ErrorCode::SpeakerProfileWriteFailed) => RpcErrorCode::SpeakerProfileWriteFailed,
        Ok(wire::ErrorCode::SpeakerNoSpeech) => RpcErrorCode::SpeakerNoSpeech,
        Ok(wire::ErrorCode::SystemTranscriptionUnsupportedOs) => {
            RpcErrorCode::SystemTranscriptionUnsupportedOs
        }
        Ok(wire::ErrorCode::SystemTranscriptionPermissionDenied) => {
            RpcErrorCode::SystemTranscriptionPermissionDenied
        }
        Ok(wire::ErrorCode::SystemTranscriptionCaptureFailed) => {
            RpcErrorCode::SystemTranscriptionCaptureFailed
        }
        Ok(wire::ErrorCode::UnsavedTranscriptMissing) => RpcErrorCode::UnsavedTranscriptMissing,
        Ok(wire::ErrorCode::SessionChanged) => RpcErrorCode::SessionChanged,
        Ok(wire::ErrorCode::HistoryMissing) => RpcErrorCode::HistoryMissing,
        Ok(wire::ErrorCode::HistoryAudioUnavailable) => RpcErrorCode::HistoryAudioUnavailable,
        Ok(wire::ErrorCode::HistoryUnavailable) => RpcErrorCode::HistoryUnavailable,
        Ok(wire::ErrorCode::HistoryProjectUnavailable) => RpcErrorCode::HistoryProjectUnavailable,
        Ok(wire::ErrorCode::HistoryEntryEmpty) => RpcErrorCode::HistoryEntryEmpty,
        Ok(wire::ErrorCode::HistoryTranscriptUnreadable) => {
            RpcErrorCode::HistoryTranscriptUnreadable
        }
        Ok(wire::ErrorCode::HistoryFull) => RpcErrorCode::HistoryFull,
        Ok(wire::ErrorCode::HistoryChanged) => RpcErrorCode::HistoryChanged,
        Ok(wire::ErrorCode::StatsUnavailable) => RpcErrorCode::StatsUnavailable,
        Ok(wire::ErrorCode::Unspecified) => {
            return Err(ProtocolError::InvalidEnum {
                field: "error code",
                value: code,
            });
        }
        Err(_unknown) => RpcErrorCode::Unknown(code),
    };
    Ok(decoded)
}

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("invalid assistant model ID")]
    InvalidModelId,
    #[error("invalid assistant skill name")]
    InvalidSkillName,
    #[error("a guided chat needs a typed question")]
    GuidedVoice,
    #[error("duplicate assistant model setting")]
    DuplicateAssistantModel,
    #[error("invalid inference message")]
    InvalidInference,
    #[error("invalid history {0}")]
    InvalidHistory(&'static str),
    #[error("invalid vocabulary {0} {1}")]
    InvalidVocabularyCount(&'static str, u64),
    #[error(transparent)]
    InvalidVocabularyDir(#[from] aria_settings::DirectoryError),
    #[error("provider.endpoint: {0}")]
    InvalidProviderEndpoint(#[from] aria_settings::LocalProviderError),
    #[error("invalid {field} value {value}")]
    InvalidEnum { field: &'static str, value: i32 },
    #[error("{} can't sign in that way from Aria", .0.display_name())]
    UnsupportedSignIn(AssistantId),

    #[error("the transcript path must be absolute and contain no NUL bytes")]
    InvalidTranscriptPath,
    #[error("a copied text is named by its 32-byte SHA-256")]
    InvalidCopiedText,
    #[error("only a session that follows calls can start from a call alert")]
    AlertWithoutCalls,
    #[error("the assistant working directory must be an absolute path")]
    RelativeWorkdir,

    #[error("missing {0}")]
    MissingBody(&'static str),

    #[error("{0} is out of range")]
    OutOfRange(&'static str),

    #[error("the prompt must not be empty")]
    EmptyPrompt,

    #[error("the text must not be empty")]
    EmptyText,

    #[error("the text must not hold a tab")]
    TabInText,

    #[error(transparent)]
    InvalidInstructions(#[from] aria_assistant::chat::InstructionsTextError),

    #[error("settings update is missing its patch")]
    MissingSettingsPatch,

    #[error("the settings snapshot is missing its settings")]
    MissingSettings,

    #[error("the speaker name is not usable")]
    SpeakerName {
        #[source]
        source: SpeakerNameError,
    },

    #[error(transparent)]
    InvalidLanguage(#[from] LanguageCodeError),

    #[error("microphone {0}")]
    InvalidMicrophone(#[from] aria_settings::MicrophoneIdError),

    #[error("the audio chunk is empty")]
    EmptyAudio,

    #[error("the audio chunk ends mid-sample")]
    PartialSample,

    #[error("the audio chunk is over {MAX_PHONE_CHUNK_BYTES} bytes")]
    AudioTooLarge,

    #[error(transparent)]
    InvalidSilenceDuration(#[from] SilenceDurationError),

    #[error(transparent)]
    InvalidAutoStop(#[from] AutoStopError),

    #[error(transparent)]
    InvalidSpeechText(#[from] SpeechTextError),

    #[error(transparent)]
    InvalidVoice(#[from] VoiceError),

    #[error(transparent)]
    InvalidSpeakingRate(SpeakingRateError),

    #[error(transparent)]
    InvalidChord(#[from] ChordError),

    #[error(transparent)]
    InvalidApplicationOverrides(#[from] OverrideError),

    #[error("chord key code {0} is not a key code")]
    ChordKeyCode(u32),

    #[error(transparent)]
    InvalidPrompt(#[from] PromptError),

    #[error(transparent)]
    InvalidChatName(#[from] ChatNameError),
    #[error(transparent)]
    InvalidQuote(#[from] QuoteError),
}

#[cfg(test)]
mod tests {
    use aria_voice::dictation::DictationError;

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn the_input_method_is_told_to_keep_or_remove_and_only_a_clear_answer_counts() {
        use wire::attach_input_method_response::Command;

        for (end, sent) in [
            (CompositionEnd::Keep, wire::CompositionEnd::Keep),
            (CompositionEnd::Remove, wire::CompositionEnd::Remove),
        ] {
            let action = CompositionAction::End {
                composition: 7,
                end,
            };
            let command =
                wire::AttachInputMethodResponse::from(InputMethodCommand { id: 1, action });
            let Some(Command::End(ended)) = command.command else {
                panic!("not an end: {command:?}");
            };
            assert_eq!((ended.composition_id, ended.end()), (7, sent));
        }

        for (outcome, read) in [
            (
                wire::CompositionOutcome::Applied as i32,
                CompositionOutcome::Applied,
            ),
            (
                wire::CompositionOutcome::Refused as i32,
                CompositionOutcome::Refused,
            ),
            (
                wire::CompositionOutcome::Unspecified as i32,
                CompositionOutcome::Unconfirmed,
            ),
            (99, CompositionOutcome::Unconfirmed),
        ] {
            let answer = wire::AttachInputMethodRequest {
                command_id: 1,
                outcome,
            };
            assert_eq!(composition_outcome(&answer), read);
        }
    }

    #[test]
    fn recording_and_continued_tell_the_client_its_quiet_limit() {
        let quiet_limit = std::time::Duration::from_millis(4_500);
        let recording = wire::RelayEvent::from(RelayStage::Recording { quiet_limit });
        let continued = wire::RelayEvent::from(RelayStage::Continued {
            taken: 320,
            quiet_limit,
        });

        assert_eq!(recording.stage(), wire::RelayStage::Recording);
        assert_eq!(recording.quiet_limit_ms, 4_500);
        assert_eq!(continued.stage(), wire::RelayStage::Continued);
        assert_eq!(continued.taken_bytes, 320);
        assert_eq!(continued.quiet_limit_ms, 4_500);
    }

    #[test]
    fn submitted_text_reads_as_completed_to_a_phone_that_ignores_the_return() {
        let submitted = wire::RelayEvent::from(RelayStage::CompletedAndSubmitted {
            text: "ship it".to_owned(),
            delivered: Some(Delivered {
                outcome: DeliveryOutcome::Inserted,
                words: None,
            }),
            history_enabled: true,
        });
        assert_eq!(submitted.stage(), wire::RelayStage::Completed);
        assert_eq!(submitted.text, "ship it");
        assert!(submitted.submitted);
        let completed = wire::RelayEvent::from(RelayStage::Completed {
            text: "ship it".to_owned(),
            delivered: Some(Delivered {
                outcome: DeliveryOutcome::Inserted,
                words: None,
            }),
            history_enabled: true,
            return_offer: None,
        });
        assert!(!completed.submitted);
        assert_eq!(completed.return_offer, None);
    }

    /// The phone keeps its own copy of the text only when the Mac's does.
    #[test]
    fn completed_says_whether_the_macs_history_keeps_the_text() {
        for history_enabled in [true, false] {
            let completed = wire::RelayEvent::from(RelayStage::Completed {
                text: "ship it".to_owned(),
                delivered: None,
                history_enabled,
                return_offer: None,
            });
            let submitted = wire::RelayEvent::from(RelayStage::CompletedAndSubmitted {
                text: "ship it".to_owned(),
                delivered: None,
                history_enabled,
            });
            assert_eq!(completed.history_enabled, Some(history_enabled));
            assert_eq!(submitted.history_enabled, Some(history_enabled));
        }
    }

    #[test]
    fn an_oversized_failure_message_is_bounded_and_keeps_its_verdict() {
        let long = "é".repeat(MAX_FAILURE_MESSAGE_BYTES);
        let status = failure_status(RpcFailure::new(RpcErrorCode::SettingsInvalid, long));
        assert!(status.message().len() <= MAX_FAILURE_MESSAGE_BYTES);
        let failure = rpc_failure(&status).expect("the verdict survives");
        assert_eq!(failure.code, RpcErrorCode::SettingsInvalid);
        assert!(failure.message.len() <= MAX_FAILURE_MESSAGE_BYTES);
        assert!(failure.message.ends_with('…'));
    }

    #[test]
    fn a_snapshot_names_the_chosen_assistant() {
        let chosen = SettingsSnapshot {
            settings: Settings {
                assistant_id: Some(AssistantId::Codex),
                ..Settings::default()
            },
            ..SettingsSnapshot::default()
        };
        assert_eq!(
            wire::SettingsSnapshot::from(&chosen).assistant_name,
            "Codex"
        );
        let unchosen = SettingsSnapshot {
            settings: Settings {
                assistant_id: None,
                ..Settings::default()
            },
            ..SettingsSnapshot::default()
        };
        let unchosen = wire::SettingsSnapshot::from(&unchosen);
        assert_eq!(unchosen.assistant_name, "");
        assert_eq!(
            unchosen.assistant_in_use(),
            wire::AssistantId::from(AssistantId::DEFAULT),
            "someone still gets the text"
        );
    }

    #[test]
    fn a_microphone_round_trips_and_a_malformed_one_is_refused() {
        let device: aria_settings::Microphone =
            "coreaudio:BuiltInMicrophoneDevice".parse().unwrap();
        for microphone in [
            aria_settings::Microphone::Automatic,
            aria_settings::Microphone::SystemDefault,
            device,
        ] {
            let snapshot = SettingsSnapshot {
                settings: Settings {
                    microphone: microphone.clone(),
                    ..Settings::default()
                },
                ..SettingsSnapshot::default()
            };
            let decoded =
                SettingsSnapshot::try_from(wire::SettingsSnapshot::from(&snapshot)).unwrap();
            assert_eq!(decoded.settings.microphone, microphone);
            let patch = SettingsPatch {
                microphone: Some(microphone),
                ..SettingsPatch::default()
            };
            assert_eq!(
                SettingsPatch::try_from(wire::SettingsPatch::from(patch.clone())).unwrap(),
                patch
            );
        }
        let refused = wire::SettingsPatch {
            microphone: Some("built-in".to_owned()),
            ..Default::default()
        };
        assert!(SettingsPatch::try_from(refused).is_err());
    }

    #[test]
    fn a_provider_endpoint_round_trips_clears_when_empty_and_refuses_a_remote_host() {
        let provider = LocalProvider::new("http://127.0.0.1:11434/v1/chat/completions").unwrap();
        let snapshot = SettingsSnapshot {
            settings: Settings {
                provider_endpoint: Some(provider.clone()),
                ..Settings::default()
            },
            ..SettingsSnapshot::default()
        };
        let decoded = SettingsSnapshot::try_from(wire::SettingsSnapshot::from(&snapshot)).unwrap();
        assert_eq!(decoded.settings.provider_endpoint, Some(provider.clone()));
        for endpoint in [Some(provider), None] {
            let patch = SettingsPatch {
                provider_endpoint: Some(endpoint),
                ..SettingsPatch::default()
            };
            assert_eq!(
                SettingsPatch::try_from(wire::SettingsPatch::from(patch.clone())).unwrap(),
                patch
            );
        }
        for refused in [
            "http://localhost:11434/v1/chat/completions",
            "http://192.168.0.1:11434/v1/chat/completions",
        ] {
            let error = SettingsPatch::try_from(wire::SettingsPatch {
                provider_endpoint: Some(refused.to_owned()),
                ..Default::default()
            })
            .unwrap_err();
            assert!(
                error.to_string().starts_with("provider.endpoint: "),
                "{refused}: {error}"
            );
        }
    }

    #[test]
    fn an_aria_key_round_trips_and_unspecified_is_refused() {
        for key in [AriaKey::RightOption, AriaKey::Fn] {
            let snapshot = SettingsSnapshot {
                revision: 1,
                settings: Settings {
                    aria_key: key,
                    ..Settings::default()
                },
                ..SettingsSnapshot::default()
            };
            let decoded =
                SettingsSnapshot::try_from(wire::SettingsSnapshot::from(&snapshot)).unwrap();
            assert_eq!(decoded.settings.aria_key, key);
            let patch = SettingsPatch::try_from(wire::SettingsPatch::from(SettingsPatch {
                aria_key: Some(key),
                ..SettingsPatch::default()
            }))
            .unwrap();
            assert_eq!(patch.aria_key, Some(key));
        }
        // An older client may still send `off`'s tag.
        const OFF_TAG: i32 = 3;
        for refused in [wire::AriaKey::Unspecified as i32, OFF_TAG] {
            let mut snapshot = wire::SettingsSnapshot::from(&SettingsSnapshot::default());
            if let Some(settings) = snapshot.settings.as_mut() {
                settings.aria_key = refused;
            }
            assert!(SettingsSnapshot::try_from(snapshot).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_settings_fault_keeps_its_position_on_the_wire() {
        let failure = RpcFailure::new(RpcErrorCode::SettingsInvalid, "fix settings.toml first")
            .with_settings_position(Some(Position { line: 3, column: 7 }));
        let status = failure_status(failure.clone());
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert_eq!(rpc_failure(&status), Some(failure));

        let settings = SettingsStatus {
            fault: Some(SettingsFault {
                message: "unknown field `bogus`".to_owned(),
                position: Some(Position { line: 2, column: 1 }),
            }),
            restart_required: vec!["phone.port".to_owned()],
            reverted: vec!["memory.enabled".to_owned()],
            revision: 7,
        };
        assert_eq!(
            SettingsStatus::from(wire::SettingsStatus::from(&settings)),
            settings
        );
        let update = UpdateResult::Updated {
            snapshot: SettingsSnapshot::default(),
            restart_required: vec!["tts.backend".to_owned()],
        };
        assert_eq!(
            UpdateResult::try_from(wire::UpdateSettingsResponse::from(update.clone())).unwrap(),
            update
        );
    }

    #[test]
    fn model_list_requires_a_known_assistant() {
        assert_eq!(
            AssistantId::try_from(wire::ListAssistantModelsRequest {
                assistant_id: wire::AssistantId::Codex as i32
            })
            .unwrap(),
            AssistantId::Codex
        );
        for assistant_id in [0, 99] {
            assert!(
                AssistantId::try_from(wire::ListAssistantModelsRequest { assistant_id }).is_err()
            );
        }
    }

    #[test]
    fn assistant_models_preserve_resets_and_reject_invalid_wire_values() {
        for model_id in [
            None,
            Some(String::new()),
            Some("provider/model:revision".to_owned()),
        ] {
            let patch = SettingsPatch {
                assistant_models: model_id
                    .map(|id| (AssistantId::Codex, id))
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            assert_eq!(
                SettingsPatch::try_from(wire::SettingsPatch::from(patch.clone())).unwrap(),
                patch
            );
        }
        let snapshot = SettingsSnapshot {
            settings: Settings {
                assistant_models: [
                    (AssistantId::ClaudeCode, "claude-example".to_owned()),
                    (AssistantId::Codex, "codex-example".to_owned()),
                    (AssistantId::Antigravity, "agy-example".to_owned()),
                ]
                .into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            SettingsSnapshot::try_from(wire::SettingsSnapshot::from(&snapshot)).unwrap(),
            snapshot
        );
        let valid = wire::AssistantModelSetting {
            assistant_id: wire::AssistantId::Codex as i32,
            model_id: "example".to_owned(),
        };
        for entries in [
            vec![wire::AssistantModelSetting {
                model_id: "--bad".to_owned(),
                ..valid.clone()
            }],
            vec![wire::AssistantModelSetting {
                assistant_id: 0,
                ..valid.clone()
            }],
            vec![wire::AssistantModelSetting {
                assistant_id: 99,
                ..valid.clone()
            }],
            vec![valid.clone(), valid],
        ] {
            assert!(
                SettingsPatch::try_from(wire::SettingsPatch {
                    assistant_models: entries.clone(),
                    ..Default::default()
                })
                .is_err()
            );
            let mut wire = wire::SettingsSnapshot::from(&snapshot);
            wire.settings.as_mut().unwrap().assistant_models = entries;
            assert!(SettingsSnapshot::try_from(wire).is_err());
        }
    }

    #[test]
    fn chat_assistant_settings_preserve_presence_and_reject_unknown_values() {
        for assistant_id in std::iter::once(None).chain(AssistantId::ALL.iter().copied().map(Some))
        {
            let patch = SettingsPatch {
                assistant_id,
                ..Default::default()
            };
            assert_eq!(
                SettingsPatch::try_from(wire::SettingsPatch::from(patch.clone())).unwrap(),
                patch
            );
            let snapshot = SettingsSnapshot {
                settings: Settings {
                    assistant_id,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert_eq!(
                SettingsSnapshot::try_from(wire::SettingsSnapshot::from(&snapshot)).unwrap(),
                snapshot
            );
        }
        for value in [0, 99] {
            assert!(
                SettingsPatch::try_from(wire::SettingsPatch {
                    assistant_id: Some(value),
                    ..Default::default()
                })
                .is_err()
            );
            let mut snapshot = wire::SettingsSnapshot::from(&SettingsSnapshot::default());
            snapshot.settings.as_mut().unwrap().assistant_id = Some(value);
            assert!(SettingsSnapshot::try_from(snapshot).is_err());
        }
    }

    #[test]
    fn output_modes_keep_their_wire_numbers() {
        for (mode, number) in [
            (OutputMode::Insert, 1),
            (OutputMode::Copy, 2),
            (OutputMode::InsertOrCopy, 3),
            (OutputMode::InsertAndSubmit, 4),
        ] {
            assert_eq!(wire::OutputMode::from(mode) as i32, number);
            assert_eq!(
                decode_enum::<wire::OutputMode>(number, "output mode").unwrap(),
                mode
            );
        }
        assert!(decode_enum::<wire::OutputMode>(0, "output mode").is_err());
    }

    fn error_code_label(code: i32) -> &'static str {
        error_code_from_wire(code).map_or("unspecified", |code| code.label())
    }

    #[test]
    fn a_dictation_failure_keeps_its_code_across_the_wire() {
        let failures = [
            DictationError::Busy,
            DictationError::RecordingAlreadyStarted,
            DictationError::Cancelled,
            DictationError::OverallTimeout(Duration::ZERO),
            DictationError::RecordingTimeout(Duration::ZERO),
            DictationError::DeliveryTimeout(Duration::ZERO),
            DictationError::DeliveryTargetChanged,
            DictationError::DeliveryInterrupted,
            DictationError::ApplicationExcluded,
            DictationError::NoSpeech,
            DictationError::SpeechModelUnavailable,
        ];

        for failure in &failures {
            let sent = error_code_to_wire(RpcErrorCode::from(failure));

            assert_eq!(
                error_code_from_wire(sent).ok(),
                Some(failure.into()),
                "{failure}"
            );
        }
    }

    #[test]
    fn a_failure_round_trips_through_the_status_details() {
        let failure = RpcFailure::new(RpcErrorCode::NoSpeech, "no speech was detected");

        let status = failure_status(failure.clone());

        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert_eq!(status.message(), failure.message);
        assert_eq!(rpc_failure(&status), Some(failure));
    }

    #[test]
    fn a_status_without_details_carries_no_aria_failure() {
        let status = Status::unavailable("connection refused");

        assert_eq!(rpc_failure(&status), None);
    }

    #[test]
    fn a_start_response_that_doesnt_say_where_its_transcript_goes_is_refused() {
        let response = wire::StartSystemTranscriptionResponse {
            saving: wire::TranscriptSaving::Unspecified as i32,
            ..Default::default()
        };

        assert!(matches!(
            SystemTranscriptionStarted::try_from(response),
            Err(ProtocolError::InvalidEnum {
                field: "transcript saving",
                ..
            })
        ));
    }

    #[test]
    fn the_start_and_status_replies_say_what_a_session_goes_without() {
        let started = SystemTranscriptionStarted::try_from(
            wire::StartSystemTranscriptionResponse::from(SystemTranscriptionStarted {
                already_running: false,
                transcript: "/tmp/transcript.txt".into(),
                saving: TranscriptSaving::History,
                speaker_model: SpeakerModel::Missing,
                text_only: Some(TextOnly::StorageUnavailable),
                session_id: Arc::from("s"),
            }),
        )
        .expect("the reply should decode");
        let status = SystemTranscriptionSnapshot::from(
            wire::GetSystemTranscriptionStatusResponse::from(SystemTranscriptionSnapshot {
                running: true,
                transcript: "/tmp/transcript.txt".into(),
                speaker_model: SpeakerModel::Missing,
                ended: None,
                explanation_needed: Some(1),
                audio_saving: Some(AudioSaving::Late),
                text_only: Some(TextOnly::NotExplained),
                unsupported_language: Some("fr".to_owned()),
                is_low_on_space: true,
                flow: None,
                call_alert: Some(CallAlert {
                    id: 7,
                    app: App {
                        id: "us.zoom.xos".to_owned(),
                        name: "Zoom".to_owned(),
                    },
                    site: None,
                }),
            }),
        );

        assert_eq!(&*started.session_id, "s");
        assert_eq!(started.speaker_model, SpeakerModel::Missing);
        assert_eq!(status.speaker_model, SpeakerModel::Missing);
        assert_eq!(started.text_only, Some(TextOnly::StorageUnavailable));
        assert_eq!(status.explanation_needed, Some(1));
        assert_eq!(status.audio_saving, Some(AudioSaving::Late));
        assert_eq!(status.text_only, Some(TextOnly::NotExplained));
        assert_eq!(status.unsupported_language.as_deref(), Some("fr"));
        let alert = status.call_alert.expect("the alert");
        assert_eq!((alert.id, alert.app.name.as_str()), (7, "Zoom"));
        assert!(status.is_low_on_space);
    }

    #[test]
    fn how_a_system_transcription_ended_crosses_the_status_reply() {
        let ended = |ended| {
            SystemTranscriptionSnapshot::from(wire::GetSystemTranscriptionStatusResponse::from(
                SystemTranscriptionSnapshot {
                    running: false,
                    transcript: "/tmp/transcript.txt".into(),
                    speaker_model: SpeakerModel::Installed,
                    ended,
                    explanation_needed: None,
                    audio_saving: None,
                    text_only: None,
                    unsupported_language: None,
                    is_low_on_space: false,
                    flow: None,
                    call_alert: None,
                },
            ))
            .ended
        };
        let failed = Ended::Failed(RpcFailure::new(
            RpcErrorCode::SystemTranscriptionPermissionDenied,
            "screen recording is not allowed",
        ));

        assert_eq!(ended(Some(failed.clone())), Some(failed));
        assert_eq!(
            ended(Some(Ended::Stopped(StopReason::AutoStop))),
            Some(Ended::Stopped(StopReason::AutoStop))
        );
        assert_eq!(
            ended(Some(Ended::Stopped(StopReason::CallEnded))),
            Some(Ended::Stopped(StopReason::CallEnded))
        );
        assert_eq!(ended(None), None);
    }

    #[test]
    fn a_question_this_build_cannot_ask_is_left_out_and_an_unknown_answer_refused() {
        let flow = FlowSnapshot::from(wire::SessionFlow {
            question: Some(wire::SessionQuestion {
                id: 1,
                kind: 99,
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(flow.question, None);

        for answer in [0, 99] {
            assert!(
                <(String, u32, Answer)>::try_from(wire::AnswerSessionRequest {
                    session_id: "s".into(),
                    question_id: 1,
                    answer,
                })
                .is_err()
            );
        }
    }

    #[test]
    fn an_invalid_assistant_model_is_refused() {
        let invalid = wire::ListAssistantModelsResponse {
            models: vec![wire::AssistantModel {
                id: String::new(),
                name: "Nameless".to_owned(),
            }],
        };

        assert!(matches!(
            Vec::<AssistantModel>::try_from(invalid),
            Err(ProtocolError::InvalidModelId)
        ));
    }

    #[test]
    fn an_empty_settings_status_answer_is_refused() {
        assert!(matches!(
            SettingsStatus::try_from(wire::GetSettingsStatusResponse { status: None }),
            Err(ProtocolError::MissingBody("settings status"))
        ));
    }

    #[test]
    fn storage_errors_keep_their_stable_category() {
        for (code, grpc) in [
            (RpcErrorCode::HistoryMissing, tonic::Code::NotFound),
            (
                RpcErrorCode::HistoryAudioUnavailable,
                tonic::Code::FailedPrecondition,
            ),
            (RpcErrorCode::HistoryUnavailable, tonic::Code::Unavailable),
            (
                RpcErrorCode::HistoryProjectUnavailable,
                tonic::Code::FailedPrecondition,
            ),
            (
                RpcErrorCode::HistoryEntryEmpty,
                tonic::Code::FailedPrecondition,
            ),
            (
                RpcErrorCode::HistoryTranscriptUnreadable,
                tonic::Code::FailedPrecondition,
            ),
            (RpcErrorCode::HistoryFull, tonic::Code::ResourceExhausted),
            (RpcErrorCode::HistoryChanged, tonic::Code::Aborted),
            (RpcErrorCode::StatsUnavailable, tonic::Code::Unavailable),
            (
                RpcErrorCode::UnsavedTranscriptMissing,
                tonic::Code::NotFound,
            ),
            (RpcErrorCode::SessionChanged, tonic::Code::Aborted),
        ] {
            assert_eq!(
                error_code_from_wire(error_code_to_wire(code)).expect("known code"),
                code
            );
            assert_eq!(
                failure_status(RpcFailure::new(code, "safe message")).code(),
                grpc
            );
        }
    }

    #[test]
    fn a_transport_category_is_the_inverse_of_its_grpc_code() {
        for (code, transport) in [
            (RpcErrorCode::ShuttingDown, TransportFailure::Unavailable),
            (RpcErrorCode::Unsupported, TransportFailure::Unimplemented),
            (
                RpcErrorCode::OverallTimeout,
                TransportFailure::DeadlineExceeded,
            ),
            (RpcErrorCode::Cancelled, TransportFailure::Cancelled),
            (RpcErrorCode::Internal, TransportFailure::Other),
            (RpcErrorCode::InvalidRequest, TransportFailure::Other),
        ] {
            assert_eq!(transport_failure(grpc_code(code)), transport, "{code}");
        }
    }

    #[test]
    fn the_zero_code_names_no_failure() {
        let unspecified = wire::ErrorCode::Unspecified as i32;

        assert!(error_code_from_wire(unspecified).is_err());
    }

    #[test]
    fn caption_snapshots_use_a_separate_payload() {
        for ended in [false, true] {
            let caption = CaptionSnapshot {
                recording: RecordingId(42),
                finalized: Arc::from("private finalized words"),
                provisional: Arc::from("private provisional words"),
                ended,
            };
            let decoded = wire::Event::from(DictationEvent::Caption(caption));
            let Some(wire::event::Payload::Caption(snapshot)) = decoded.payload else {
                panic!("caption must not become a stage");
            };
            assert_eq!(snapshot.recording_id, 42);
            assert_eq!(snapshot.finalized, "private finalized words");
            assert_eq!(snapshot.provisional, "private provisional words");
            assert_eq!(snapshot.ended, ended);
        }
    }

    #[test]
    fn ghost_snapshots_carry_their_placement() {
        let ghost = GhostSnapshot {
            recording: RecordingId(42),
            text: Arc::from("private unconfirmed words"),
            placement: Some(Placement {
                caret: Rect {
                    x: 10.0,
                    y: 20.0,
                    width: 1.0,
                    height: 16.0,
                },
                field: None,
                font: Some(aria_platform::delivery::Font {
                    name: "Helvetica".to_owned(),
                    size: 13.0,
                }),
            }),
            typed_scalars: 7,
        };
        let decoded = wire::Event::from(DictationEvent::Ghost(ghost));
        let Some(wire::event::Payload::Ghost(snapshot)) = decoded.payload else {
            panic!("a ghost keeps its own payload");
        };
        assert_eq!(snapshot.text, "private unconfirmed words");
        assert_eq!(snapshot.typed_scalars, 7);
        let placement = snapshot.placement.expect("placement survives");
        assert_eq!(placement.caret.expect("caret survives").height, 16.0);
        assert_eq!(placement.field, None);
        assert_eq!(placement.font_name, "Helvetica");
        assert_eq!(placement.font_size, 13.0);
    }

    #[test]
    fn every_dictation_stage_survives_the_round_trip() {
        let stages = [
            DictationStage::Recording {
                id: RecordingId(7),
                origin: aria_voice::dictation::RecordingOrigin::Local,
                delivery: DeliveryMode::Complete,
                route: aria_voice::dictation::TranscriptRoute::Deliver,
            },
            DictationStage::Recording {
                id: RecordingId(8),
                origin: aria_voice::dictation::RecordingOrigin::Local,
                delivery: DeliveryMode::Complete,
                route: aria_voice::dictation::TranscriptRoute::TranscriptOnly,
            },
            DictationStage::Recording {
                id: RecordingId(9),
                origin: aria_voice::dictation::RecordingOrigin::Local,
                delivery: DeliveryMode::Complete,
                route: aria_voice::dictation::TranscriptRoute::HistoryOnly,
            },
            DictationStage::Capturing {
                id: RecordingId(7),
                microphone: CapturedMicrophone::Device {
                    id: InputDeviceId::new("coreaudio:usb"),
                },
            },
            DictationStage::Capturing {
                id: RecordingId(7),
                microphone: CapturedMicrophone::Pushed,
            },
            DictationStage::Capturing {
                id: RecordingId(7),
                microphone: CapturedMicrophone::Prerecorded,
            },
            DictationStage::Capturing {
                id: RecordingId(7),
                microphone: CapturedMicrophone::Remote(RecordingDevice::Phone),
            },
            DictationStage::Capturing {
                id: RecordingId(7),
                microphone: CapturedMicrophone::Remote(RecordingDevice::Watch),
            },
            DictationStage::Vocabulary {
                id: RecordingId(7),
                readiness: VocabularyReadiness::Loading,
            },
            DictationStage::Vocabulary {
                id: RecordingId(7),
                readiness: VocabularyReadiness::Ready,
            },
            DictationStage::Vocabulary {
                id: RecordingId(7),
                readiness: VocabularyReadiness::Empty,
            },
            DictationStage::Loudness {
                id: RecordingId(7),
                loudness: Loudness::TooQuiet,
            },
            DictationStage::Loudness {
                id: RecordingId(7),
                loudness: Loudness::Audible,
            },
            DictationStage::Transcribing,
            DictationStage::Delivering,
            DictationStage::Delivered {
                outcome: None,
                words: 0,
            },
            DictationStage::Delivered {
                outcome: Some(DeliveryOutcome::Inserted),
                words: 14,
            },
            DictationStage::Delivered {
                outcome: Some(DeliveryOutcome::Copied),
                words: 1,
            },
            DictationStage::Delivered {
                outcome: Some(DeliveryOutcome::InHistory),
                words: 3,
            },
            DictationStage::Delivered {
                outcome: Some(DeliveryOutcome::NotTyped),
                words: 3,
            },
            DictationStage::Cancelled,
            DictationStage::Failed(RpcErrorCode::NoSpeech),
            DictationStage::Failed(RpcErrorCode::Unknown(9_999)),
            DictationStage::SegmentTranscribed {
                text: Arc::from("a segment"),
                speaker: None,
            },
            DictationStage::SegmentTranscribed {
                text: Arc::from("a segment"),
                speaker: Some(SpeakerName::new("ada").expect("a valid name")),
            },
            DictationStage::SegmentDelivered,
            DictationStage::SegmentQueued,
            DictationStage::Undone { id: RecordingId(7) },
            DictationStage::UndoRefused { id: RecordingId(8) },
            DictationStage::SpeakerChanged(HeardSpeaker::Undecided),
            DictationStage::SpeakerChanged(HeardSpeaker::Typed(None)),
            DictationStage::SpeakerChanged(HeardSpeaker::Typed(Some(
                SpeakerName::new("ada").expect("a valid name"),
            ))),
            DictationStage::SpeakerChanged(HeardSpeaker::KeptOut),
        ];

        for stage in stages {
            let sent = wire::DictationEvent::from(stage.clone());

            assert_eq!(
                DictationStage::try_from(&sent).expect("the stage should decode"),
                stage
            );
        }
    }

    #[test]
    fn capturing_names_a_mac_device_and_pushed_audio_as_the_phone() {
        use wire::dictation_event::Microphone;
        let on = |microphone| {
            wire::DictationEvent::from(DictationStage::Capturing {
                id: RecordingId(3),
                microphone,
            })
        };

        let device = on(CapturedMicrophone::Device {
            id: InputDeviceId::new("coreaudio:usb"),
        });
        let phone = on(CapturedMicrophone::Pushed);

        assert_eq!(device.recording_id, 3);
        assert_eq!(
            device.microphone,
            Some(Microphone::Device(wire::MicrophoneDevice {
                id: "coreaudio:usb".to_owned(),
            }))
        );
        assert_eq!(
            phone.microphone,
            Some(Microphone::Phone(wire::AttachedPhone {}))
        );
    }

    #[test]
    fn a_remote_device_this_daemon_does_not_know_reads_as_no_microphone() {
        for device in [wire::RecordingDevice::Unspecified as i32, 99] {
            let event = wire::DictationEvent {
                stage: wire::DictationStage::Capturing as i32,
                recording_id: 3,
                microphone: Some(wire::dictation_event::Microphone::Remote(
                    wire::RemoteRecording { device },
                )),
                ..Default::default()
            };

            assert_eq!(
                DictationStage::try_from(&event).expect("an unknown device is not fatal"),
                DictationStage::Capturing {
                    id: RecordingId(3),
                    microphone: CapturedMicrophone::Prerecorded,
                }
            );
        }
    }

    #[test]
    fn an_unspecified_stage_is_refused() {
        let event = wire::DictationEvent {
            stage: 0,
            ..Default::default()
        };

        assert!(DictationStage::try_from(&event).is_err());
        let event = wire::SpeechEvent {
            stage: 0,
            error_code: 0,
        };
        assert!(SpeechStage::try_from(&event).is_err());
    }

    #[test]
    fn every_speech_stage_survives_the_round_trip() {
        let stages = [
            SpeechStage::Synthesizing,
            SpeechStage::Speaking,
            SpeechStage::Spoken,
            SpeechStage::Stopped,
            SpeechStage::Cancelled,
            SpeechStage::Failed(RpcErrorCode::SynthesisFailed),
            SpeechStage::Failed(RpcErrorCode::Unknown(9_999)),
        ];

        for stage in stages {
            let sent = wire::SpeechEvent::from(stage);

            assert_eq!(
                SpeechStage::try_from(&sent).expect("the stage should decode"),
                stage
            );
        }
    }

    #[test]
    fn every_chat_stage_survives_the_round_trip() {
        let kinds = [
            ChatStageKind::Working(Step::Thinking),
            ChatStageKind::Working(Step::Skill("pair".to_owned())),
            ChatStageKind::Working(Step::Unknown(9)),
            ChatStageKind::Replied(ChatReply {
                text: "hi".to_owned(),
                delivery_error: None,
                copied: true,
                history_entry_id: Some(12),
            }),
            ChatStageKind::Replied(ChatReply {
                text: "hi".to_owned(),
                delivery_error: Some(RpcErrorCode::DeliveryTargetChanged),
                copied: false,
                history_entry_id: None,
            }),
            ChatStageKind::Failed {
                code: RpcErrorCode::AssistantUnavailable,
                message: "claude is missing".to_owned(),
                history_entry_id: Some(13),
            },
            ChatStageKind::Failed {
                code: RpcErrorCode::Unknown(9_999),
                message: String::new(),
                history_entry_id: None,
            },
        ];

        for kind in kinds {
            let stage = ChatStage {
                ticket: Ticket(7),
                assistant_id: AssistantId::Codex,
                kind,
            };
            let sent = wire::ChatEvent::from(stage.clone());

            assert_eq!(
                ChatStage::try_from(&sent).expect("the stage should decode"),
                stage
            );
            assert!(matches!(
                ChatStage::try_from(&wire::ChatEvent {
                    assistant_id: 0,
                    ..sent
                }),
                Err(ProtocolError::InvalidEnum {
                    field: "assistant_id",
                    ..
                })
            ));
        }
        // An older daemon's THINKING carried no step at all.
        let stale = wire::ChatEvent {
            stage: wire::ChatStage::Working as i32,
            assistant_id: wire::AssistantId::Codex as i32,
            ticket: 7,
            ..Default::default()
        };
        assert!(matches!(
            ChatStage::try_from(&stale),
            Err(ProtocolError::InvalidEnum { field: "step", .. })
        ));
    }

    fn ask_call(chat: ChatChoice) -> AskCall {
        AskCall {
            text: "say hi".to_owned(),
            chat,
            assistant_id: AssistantId::Codex,
            model_id: Some("mini".to_owned()),
            output_mode: Some(OutputMode::Copy),
            own_voice: true,
            tap_cancels: true,
        }
    }

    fn started_ask() -> wire::AskRequest {
        wire::AskRequest::from(ask_call(ChatChoice::Start {
            workdir: "/tmp".into(),
            quote: None,
        }))
    }

    fn planning() -> ChatName {
        ChatName::new("planning").expect("a valid name")
    }

    #[test]
    fn each_chat_choice_round_trips() {
        for chat in [
            ChatChoice::Folder {
                workdir: "/tmp".into(),
                new_session: true,
            },
            ChatChoice::Named {
                name: planning(),
                workdir: Some("/tmp".into()),
                new_session: true,
            },
            ChatChoice::Named {
                name: planning(),
                workdir: None,
                new_session: false,
            },
            ChatChoice::Start {
                workdir: "/tmp".into(),
                quote: None,
            },
            ChatChoice::Start {
                workdir: "/tmp".into(),
                quote: Some(Quoted {
                    text: Quote::new("the notes".to_owned()).expect("a valid quote"),
                    entry: Some(7),
                }),
            },
        ] {
            let call = ask_call(chat);

            let sent = wire::AskRequest::from(call.clone());

            assert_eq!(AskCall::try_from(sent).expect("decodes"), call);
        }
    }

    #[test]
    fn a_guided_ask_keeps_the_question_separate_and_requires_one_valid_guide() {
        use wire::guided_chat::Guide;
        let guided = |guide| wire::AskRequest {
            chat: Some(wire::ask_request::Chat::Guided(wire::GuidedChat {
                workdir: "/tmp".to_owned(),
                guide,
            })),
            own_voice: false,
            ..started_ask()
        };
        for guide in [
            Guide::PromptId("polish".to_owned()),
            Guide::Skill("draft".to_owned()),
        ] {
            let request = guided(Some(guide));
            let call = AskCall::try_from(request.clone()).expect("typed ask");
            assert_eq!(call.text, "say hi");
            assert_eq!(wire::AskRequest::from(call), request);
            assert!(matches!(
                AskCall::try_from(wire::AskRequest {
                    own_voice: true,
                    ..request
                }),
                Err(ProtocolError::GuidedVoice)
            ));
        }
        for guide in [
            None,
            Some(Guide::PromptId("../p".to_owned())),
            Some(Guide::Skill("draft\n/other".to_owned())),
            Some(Guide::Skill(String::new())),
        ] {
            assert!(AskCall::try_from(guided(guide)).is_err());
        }
    }

    #[test]
    fn a_quoted_entry_without_its_quote_is_refused() {
        let request = wire::AskRequest {
            chat: Some(wire::ask_request::Chat::Start(wire::StartChat {
                workdir: "/tmp".to_owned(),
                quote: None,
                quoted_entry_id: Some(7),
            })),
            ..started_ask()
        };

        assert!(matches!(
            AskCall::try_from(request),
            Err(ProtocolError::MissingBody("quote"))
        ));
    }

    #[test]
    fn a_started_chats_invalid_quote_is_refused() {
        let request = wire::AskRequest {
            chat: Some(wire::ask_request::Chat::Start(wire::StartChat {
                workdir: "/tmp".to_owned(),
                quote: Some(" \n".to_owned()),
                quoted_entry_id: None,
            })),
            ..started_ask()
        };

        assert!(matches!(
            AskCall::try_from(request),
            Err(ProtocolError::InvalidQuote(_))
        ));
    }

    #[test]
    fn an_ask_without_a_chat_is_refused() {
        assert!(matches!(
            AskCall::try_from(wire::AskRequest {
                chat: None,
                ..started_ask()
            }),
            Err(ProtocolError::MissingBody("chat"))
        ));
    }

    #[test]
    fn an_ask_without_the_folder_its_choice_needs_is_refused() {
        use wire::ask_request::Chat;
        let ask = |chat| wire::AskRequest {
            chat: Some(chat),
            ..started_ask()
        };

        for folderless in [
            Chat::Folder(wire::FolderChat::default()),
            Chat::Start(wire::StartChat::default()),
            Chat::Guided(wire::GuidedChat::default()),
        ] {
            assert!(matches!(
                AskCall::try_from(ask(folderless)),
                Err(ProtocolError::MissingBody("assistant working directory"))
            ));
        }
    }

    #[test]
    fn a_chat_key_named_like_a_folder_is_refused() {
        let key = |name: &str| wire::ChatKey {
            assistant_id: wire::AssistantId::Codex as i32,
            name: name.to_owned(),
        };

        assert!(ChatKey::try_from(key("proj")).is_ok());
        for request in [
            ChatKey::try_from(wire::ListPendingAsksRequest {
                chat: Some(key("/Users/me/proj")),
            }),
            ChatKey::try_from(wire::CancelChatRequest {
                chat: Some(key("/Users/me/proj")),
            }),
            ChatKey::try_from(wire::DeleteChatRequest {
                chat: Some(key("/Users/me/proj")),
            }),
        ] {
            assert!(
                matches!(request, Err(ProtocolError::InvalidChatName(_))),
                "{request:?}"
            );
        }
    }

    #[test]
    fn an_ask_with_a_relative_folder_is_refused() {
        use wire::ask_request::Chat;
        let ask = |chat| wire::AskRequest {
            chat: Some(chat),
            ..started_ask()
        };

        for relative in [
            ask(Chat::Folder(wire::FolderChat {
                workdir: "proj".to_owned(),
                new_session: false,
            })),
            ask(Chat::Named(wire::NamedChat {
                name: "planning".to_owned(),
                workdir: "proj".to_owned(),
                new_session: false,
            })),
            ask(Chat::Start(wire::StartChat {
                workdir: "proj".to_owned(),
                quote: None,
                quoted_entry_id: None,
            })),
        ] {
            let decoded = AskCall::try_from(relative);
            assert!(
                matches!(decoded, Err(ProtocolError::RelativeWorkdir)),
                "{decoded:?}"
            );
        }
    }

    #[test]
    fn a_bad_ask_is_refused() {
        let bare = started_ask();
        for model_id in ["bad\0id", "two words", "--option", &"x".repeat(201)] {
            assert!(matches!(
                AskCall::try_from(wire::AskRequest {
                    model_id: model_id.to_owned(),
                    ..bare.clone()
                }),
                Err(ProtocolError::InvalidModelId)
            ));
        }
        assert!(matches!(
            AskCall::try_from(wire::AskRequest {
                text: "  ".to_owned(),
                ..bare.clone()
            }),
            Err(ProtocolError::EmptyPrompt)
        ));
        assert!(matches!(
            AskCall::try_from(wire::AskRequest {
                assistant_id: 0,
                ..bare.clone()
            }),
            Err(ProtocolError::InvalidEnum {
                field: "assistant_id",
                ..
            })
        ));
        assert_eq!(
            AskCall::try_from(wire::AskRequest {
                model_id: String::new(),
                ..bare
            })
            .expect("decodes")
            .model_id,
            None
        );
    }

    #[test]
    fn an_ask_with_a_blank_overlong_or_multiline_chat_name_is_refused() {
        let named = |name: &str| wire::AskRequest {
            chat: Some(wire::ask_request::Chat::Named(wire::NamedChat {
                name: name.to_owned(),
                ..Default::default()
            })),
            ..started_ask()
        };

        assert!(matches!(
            AskCall::try_from(named(" planning "))
                .expect("a padded name decodes")
                .chat,
            ChatChoice::Named { name, .. } if name.as_str() == "planning"
        ));
        for name in ["  ", "two\nlines", &"x".repeat(129), "/Users/me/proj"] {
            assert!(
                matches!(
                    AskCall::try_from(named(name)),
                    Err(ProtocolError::InvalidChatName(_))
                ),
                "{name:?}"
            );
        }
    }

    #[test]
    fn an_ask_response_round_trips_its_chat() {
        let chat = ChatKey {
            assistant_id: AssistantId::Codex,
            name: planning(),
        };
        for sent in [(Ticket(42), Some(chat)), (Ticket(43), None)] {
            let response = wire::AskResponse::from(sent.clone());
            assert_eq!(
                <(Ticket, Option<ChatKey>)>::try_from(response).expect("decodes"),
                sent
            );
        }
    }

    #[test]
    fn a_dictation_request_keeps_its_route_across_the_wire() {
        for route in [
            DictationRoute::Deliver(DictationOverrides {
                output_mode: Some(OutputMode::Copy),
                delivery_mode: Some(DeliveryMode::Complete),
            }),
            DictationRoute::Deliver(DictationOverrides::default()),
            DictationRoute::TranscriptOnly,
            DictationRoute::HistoryOnly,
        ] {
            let request = DictationRequest {
                stop_mode: StopMode::Manual,
                route,
                project: aria_voice::dictation::ProjectChoice::Default,
                inputs: aria_kit::audio::Inputs::Any,
            };

            let sent = wire::StartDictationRequest::from(request.clone());
            assert_eq!(
                DictationRequest::try_from(sent).expect("the request should decode"),
                request
            );
        }
    }

    #[test]
    fn a_request_without_a_route_is_refused() {
        let request = wire::StartDictationRequest {
            stop_mode: wire::StopMode::Manual as i32,
            ..Default::default()
        };

        assert!(matches!(
            DictationRequest::try_from(request),
            Err(ProtocolError::MissingBody("route"))
        ));
    }

    #[test]
    fn a_request_without_a_stop_mode_is_refused() {
        assert!(matches!(
            DictationRequest::try_from(wire::StartDictationRequest::default()),
            Err(ProtocolError::InvalidEnum {
                field: "stop mode",
                ..
            })
        ));
    }

    #[test]
    fn history_keep_audio_preserves_wire_presence() {
        for history_keep_audio in [None, Some(false), Some(true)] {
            let patch = SettingsPatch {
                history_keep_audio,
                ..Default::default()
            };
            assert_eq!(
                SettingsPatch::try_from(wire::SettingsPatch::from(patch.clone())).unwrap(),
                patch
            );
            let mut snapshot = wire::SettingsSnapshot::from(&SettingsSnapshot::default());
            snapshot.settings.as_mut().unwrap().history_keep_audio =
                history_keep_audio.unwrap_or(false);
            let decoded = SettingsSnapshot::try_from(snapshot).unwrap();
            assert_eq!(
                decoded.settings.history_keep_audio,
                history_keep_audio.unwrap_or(false)
            );
            assert_eq!(
                SettingsSnapshot::try_from(wire::SettingsSnapshot::from(&decoded)).unwrap(),
                decoded
            );
        }
    }

    #[test]
    fn a_transcription_language_crosses_the_wire_and_an_older_daemon_sends_none() {
        let french: aria_kit::transcription::Language = "fr".parse().unwrap();
        let patch = SettingsPatch {
            transcription_language: Some(french.clone()),
            ..Default::default()
        };
        let sent = wire::SettingsPatch::from(patch.clone());
        assert_eq!(SettingsPatch::try_from(sent).unwrap(), patch);
        let refused = wire::SettingsPatch {
            transcription_language: Some("not a language".to_owned()),
            ..Default::default()
        };
        assert!(SettingsPatch::try_from(refused).is_err());

        let snapshot = SettingsSnapshot {
            settings: Settings {
                transcription_language: french,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut sent = wire::SettingsSnapshot::from(&snapshot);
        assert_eq!(SettingsSnapshot::try_from(sent.clone()).unwrap(), snapshot);
        sent.settings
            .as_mut()
            .unwrap()
            .transcription_language
            .clear();
        assert_eq!(
            SettingsSnapshot::try_from(sent).unwrap(),
            SettingsSnapshot::default()
        );
    }

    #[test]
    fn what_follows_a_call_crosses_the_wire_and_an_older_daemon_sends_none() {
        for (transcription_after_call, word) in [
            (AfterCall::BuiltInNote, "note"),
            (
                AfterCall::Prompt(PromptId::new("none").unwrap()),
                "prompt:none",
            ),
            (AfterCall::Nothing, "none"),
        ] {
            let patch = SettingsPatch {
                transcription_after_call: Some(transcription_after_call.clone()),
                ..Default::default()
            };
            let sent = wire::SettingsPatch::from(patch.clone());
            assert_eq!(sent.transcription_after_call.as_deref(), Some(word));
            assert_eq!(SettingsPatch::try_from(sent).unwrap(), patch);
            let snapshot = SettingsSnapshot {
                settings: Settings {
                    transcription_after_call,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut sent = wire::SettingsSnapshot::from(&snapshot);
            assert_eq!(SettingsSnapshot::try_from(sent.clone()).unwrap(), snapshot);
            sent.settings
                .as_mut()
                .unwrap()
                .transcription_after_call
                .clear();
            assert_eq!(
                SettingsSnapshot::try_from(sent).unwrap(),
                SettingsSnapshot::default()
            );
        }
        let refused = wire::SettingsPatch {
            transcription_after_call: Some("not an ID".to_owned()),
            ..Default::default()
        };
        assert!(SettingsPatch::try_from(refused).is_err());
    }

    #[test]
    fn audio_retention_keeps_its_wire_numbers_and_only_a_snapshot_may_omit_it() {
        for (transcription_audio_retention, number) in [
            (AudioRetention::UntilFinal, 1),
            (AudioRetention::OneDay, 2),
            (AudioRetention::WithTranscript, 3),
        ] {
            let patch = SettingsPatch {
                transcription_audio_retention: Some(transcription_audio_retention),
                ..Default::default()
            };
            let sent = wire::SettingsPatch::from(patch.clone());
            assert_eq!(sent.transcription_audio_retention, Some(number));
            assert_eq!(SettingsPatch::try_from(sent).unwrap(), patch);

            let snapshot = SettingsSnapshot {
                settings: Settings {
                    transcription_audio_retention,
                    ..Default::default()
                },
                ..Default::default()
            };
            let sent = wire::SettingsSnapshot::from(&snapshot);
            assert_eq!(
                sent.settings
                    .as_ref()
                    .unwrap()
                    .transcription_audio_retention,
                number
            );
            assert_eq!(SettingsSnapshot::try_from(sent).unwrap(), snapshot);
        }

        let absent = SettingsPatch::try_from(wire::SettingsPatch::default()).unwrap();
        assert_eq!(absent.transcription_audio_retention, None);
        for refused in [0, 99] {
            let patch = wire::SettingsPatch {
                transcription_audio_retention: Some(refused),
                ..Default::default()
            };
            assert!(SettingsPatch::try_from(patch).is_err(), "{refused}");
        }

        let mut older = wire::SettingsSnapshot::from(&SettingsSnapshot::default());
        older
            .settings
            .as_mut()
            .unwrap()
            .transcription_audio_retention = 0;
        assert_eq!(
            SettingsSnapshot::try_from(older)
                .unwrap()
                .settings
                .transcription_audio_retention,
            AudioRetention::UntilFinal
        );
    }

    #[test]
    fn mute_sound_preserves_snapshot_value_and_patch_presence_on_the_wire() {
        for mute_sound in [false, true] {
            let snapshot = SettingsSnapshot {
                revision: 4,
                settings: Settings {
                    mute_sound,
                    ..Default::default()
                },
                ..SettingsSnapshot::default()
            };
            let decoded = wire::SettingsSnapshot::from(&snapshot);
            assert_eq!(SettingsSnapshot::try_from(decoded).unwrap(), snapshot);
        }
        for mute_sound in [None, Some(false), Some(true)] {
            let patch = SettingsPatch {
                mute_sound,
                ..Default::default()
            };
            let decoded = wire::SettingsPatch::from(patch.clone());
            assert_eq!(SettingsPatch::try_from(decoded).unwrap(), patch);
        }
    }

    #[test]
    fn hold_microphone_survives_the_wire() {
        for hold_microphone in [false, true] {
            let snapshot = SettingsSnapshot {
                revision: 4,
                settings: Settings {
                    hold_microphone,
                    ..Default::default()
                },
                ..SettingsSnapshot::default()
            };
            let decoded = wire::SettingsSnapshot::from(&snapshot);
            assert_eq!(SettingsSnapshot::try_from(decoded).unwrap(), snapshot);
        }
        for hold_microphone in [None, Some(false), Some(true)] {
            let patch = SettingsPatch {
                hold_microphone,
                ..Default::default()
            };
            let decoded = wire::SettingsPatch::from(patch.clone());
            assert_eq!(SettingsPatch::try_from(decoded).unwrap(), patch);
        }
    }

    #[test]
    fn return_sends_survives_the_wire() {
        for return_sends in [false, true] {
            let snapshot = SettingsSnapshot {
                revision: 4,
                settings: Settings {
                    return_sends,
                    ..Default::default()
                },
                ..SettingsSnapshot::default()
            };
            let decoded = wire::SettingsSnapshot::from(&snapshot);
            assert_eq!(SettingsSnapshot::try_from(decoded).unwrap(), snapshot);
        }
        for return_sends in [None, Some(false), Some(true)] {
            let patch = SettingsPatch {
                return_sends,
                ..Default::default()
            };
            let decoded = wire::SettingsPatch::from(patch.clone());
            assert_eq!(SettingsPatch::try_from(decoded).unwrap(), patch);
        }
    }

    #[test]
    fn phone_submits_survives_the_wire() {
        for phone_submits in [false, true] {
            let snapshot = SettingsSnapshot {
                revision: 4,
                settings: Settings {
                    phone_submits,
                    ..Default::default()
                },
                ..SettingsSnapshot::default()
            };
            let encoded = wire::SettingsSnapshot::from(&snapshot).encode_to_vec();
            let decoded = wire::SettingsSnapshot::decode(encoded.as_slice()).unwrap();
            assert_eq!(SettingsSnapshot::try_from(decoded).unwrap(), snapshot);
        }
        for phone_submits in [None, Some(false), Some(true)] {
            let patch = SettingsPatch {
                phone_submits,
                ..Default::default()
            };
            let encoded = wire::SettingsPatch::from(patch.clone()).encode_to_vec();
            let decoded = wire::SettingsPatch::decode(encoded.as_slice()).unwrap();
            assert_eq!(SettingsPatch::try_from(decoded).unwrap(), patch);
        }
    }

    #[test]
    fn auto_stop_off_and_values_survive_the_wire() {
        let ten_seconds = Some(AutoStop::new(Duration::from_secs(10)).unwrap());
        for auto_stop in [None, ten_seconds] {
            let snapshot = SettingsSnapshot {
                revision: 4,
                settings: Settings {
                    auto_stop,
                    ..Default::default()
                },
                ..SettingsSnapshot::default()
            };
            let decoded = wire::SettingsSnapshot::from(&snapshot);
            assert_eq!(SettingsSnapshot::try_from(decoded).unwrap(), snapshot);
        }
        for auto_stop in [None, Some(None), Some(ten_seconds)] {
            let patch = SettingsPatch {
                auto_stop,
                ..Default::default()
            };
            let decoded = wire::SettingsPatch::from(patch.clone());
            assert_eq!(SettingsPatch::try_from(decoded).unwrap(), patch);
        }
    }

    #[test]
    fn streaming_availability_crosses_the_wire_unchanged() {
        let snapshot = SettingsSnapshot {
            streaming_unavailable: StreamingSupport::of(
                aria_settings::testing::file("[stt]\nbackend = \"whisper-candle\"\n").choices(),
            ),
            revision: 3,
            settings: Settings::default(),
            ..SettingsSnapshot::default()
        };

        let wire = wire::SettingsSnapshot::from(&snapshot);

        let listed = &wire.streaming_unavailable;
        assert_eq!(listed.len(), OutputMode::ALL.len());
        assert!(listed.contains(&wire::StreamingUnavailableOutput {
            output_mode: wire::OutputMode::Copy as i32,
            reason: wire::StreamingUnavailable::Copy as i32,
        }));
        let decoded = SettingsSnapshot::try_from(wire)
            .unwrap()
            .streaming_unavailable;
        assert_eq!(decoded, snapshot.streaming_unavailable);
    }

    #[test]
    fn application_overrides_cross_the_wire_validated() {
        let overrides = ApplicationOverrides::new([(
            ApplicationId::new("com.apple.Terminal").unwrap(),
            ApplicationOverride {
                excluded: true,
                call_alerts: Some(false),
                overrides: DictationOverrides {
                    output_mode: Some(OutputMode::InsertAndSubmit),
                    delivery_mode: None,
                },
            },
        )])
        .unwrap();
        let snapshot = SettingsSnapshot {
            revision: 2,
            settings: Settings {
                application_overrides: overrides.clone(),
                ..Default::default()
            },
            ..SettingsSnapshot::default()
        };
        let decoded = wire::SettingsSnapshot::from(&snapshot);
        assert_eq!(SettingsSnapshot::try_from(decoded).unwrap(), snapshot);

        for application_overrides in [
            None,
            Some(ApplicationOverrides::default().into()),
            Some(ApplicationOverridesPatch {
                keeps_call_alerts: [ApplicationId::new("com.apple.Notes").unwrap()].into(),
                overrides: ApplicationOverrides::new(
                    overrides
                        .iter()
                        .map(|(id, entry)| (id.clone(), *entry))
                        .chain([(
                            ApplicationId::new("com.apple.Notes").unwrap(),
                            ApplicationOverride::default(),
                        )]),
                )
                .unwrap(),
            }),
        ] {
            let patch = SettingsPatch {
                application_overrides,
                ..Default::default()
            };
            let decoded = wire::SettingsPatch::from(patch.clone());
            assert_eq!(SettingsPatch::try_from(decoded).unwrap(), patch);
        }

        let spaced_id = wire::ApplicationOverrides {
            entries: vec![wire::ApplicationOverride {
                application_id: "com.apple Notes".into(),
                overrides: Some(wire::DictationOverrides::default()),
                excluded: false,
                call_alerts: wire::ApplicationCallAlerts::Follow as i32,
            }],
        };
        assert!(matches!(
            ApplicationOverrides::try_from(spaced_id),
            Err(ProtocolError::InvalidApplicationOverrides(
                OverrideError::IdCharacters
            ))
        ));
    }

    #[test]
    fn a_client_that_says_nothing_of_call_alerts_leaves_them_as_they_are() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.toml");
        let zoom = "[application_overrides.\"us.zoom.xos\"]\ncall_alerts = false\n";
        std::fs::write(&path, zoom).unwrap();
        let store = aria_settings::SettingsStore::open(&path).unwrap();
        let older = wire::SettingsPatch {
            application_overrides: Some(wire::ApplicationOverrides {
                entries: vec![wire::ApplicationOverride {
                    application_id: "us.zoom.xos".into(),
                    excluded: true,
                    overrides: Some(wire::DictationOverrides::default()),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        };

        store.modify(older.try_into().unwrap()).unwrap();

        let stored = store.snapshot().unwrap().settings.application_overrides;
        let zoom = stored.get("us.zoom.xos").unwrap();
        assert!(zoom.excluded);
        assert_eq!(zoom.call_alerts, Some(false));
    }

    fn wire_list(status: &mut wire::VocabularyStatus) -> &mut wire::VocabularyList {
        let Some(wire::vocabulary_status::Status::Folder(folder)) = &mut status.status else {
            panic!("not a folder status");
        };
        folder.list.as_mut().unwrap()
    }

    #[test]
    fn vocabulary_status_keeps_its_shape_and_bounds_its_counts() {
        use aria_indexer::{Activity, Completeness, Failure, List, MAX_PARTS, Parts, Status};
        let list = List {
            terms: 2048,
            found: 2665,
            completeness: Completeness::OutOfTime,
            is_stale: true,
            parts: None,
        };
        for status in [
            Status::Disabled,
            Status::Folder {
                project_root: None,
                list: None,
                activity: Activity::Idle,
            },
            Status::Folder {
                project_root: Some("/work/aria".into()),
                list: None,
                activity: Activity::Failed(Failure::Evicted),
            },
            Status::Folder {
                project_root: Some("/work/aria".into()),
                list: Some(list.clone()),
                activity: Activity::Refreshing,
            },
            Status::Folder {
                project_root: Some("/work/aria".into()),
                list: Some(List {
                    completeness: Completeness::Whole,
                    ..list
                }),
                activity: Activity::Failed(Failure::Limit),
            },
            Status::Folder {
                project_root: Some("/work".into()),
                list: Some(List {
                    terms: MAX_LISTED as usize,
                    found: aria_indexer::MAX_FOUND,
                    completeness: Completeness::Whole,
                    is_stale: false,
                    parts: Some(Parts {
                        ready: MAX_PARTS - 1,
                        total: MAX_PARTS,
                    }),
                }),
                activity: Activity::Idle,
            },
        ] {
            assert_eq!(
                Status::try_from(wire::VocabularyStatus::from(status.clone())).unwrap(),
                status
            );
        }
        let mut oversized = wire::VocabularyStatus::from(Status::Folder {
            project_root: Some("/work/aria".into()),
            list: Some(list),
            activity: Activity::Idle,
        });
        let mut unspecified = oversized.clone();
        let mut too_many_terms = oversized.clone();
        wire_list(&mut oversized).found_count = MAX_FOUND + 1;
        wire_list(&mut too_many_terms).term_count = MAX_LISTED + 1;
        wire_list(&mut unspecified).completeness = wire::VocabularyCompleteness::Unspecified as i32;
        assert!(matches!(
            Status::try_from(oversized),
            Err(ProtocolError::InvalidVocabularyCount("found count", _))
        ));
        assert!(matches!(
            Status::try_from(too_many_terms),
            Err(ProtocolError::InvalidVocabularyCount("term count", _))
        ));
        assert!(matches!(
            Status::try_from(unspecified),
            Err(ProtocolError::InvalidEnum {
                field: "vocabulary completeness",
                ..
            })
        ));
        assert!(matches!(
            Status::try_from(wire::VocabularyStatus { status: None }),
            Err(ProtocolError::MissingBody(_))
        ));
    }

    /// A group has at most `MAX_PARTS` parts, and no more ready parts than
    /// parts.
    #[test]
    fn a_groups_part_counts_are_checked() {
        use aria_indexer::{Activity, Completeness, List, MAX_PARTS, Status};
        let status = |ready: u32, total: u32| {
            let mut wire = wire::VocabularyStatus::from(Status::Folder {
                project_root: Some("/work".into()),
                list: Some(List {
                    terms: 3,
                    found: 3,
                    completeness: Completeness::Whole,
                    is_stale: false,
                    parts: None,
                }),
                activity: Activity::Idle,
            });
            let list = wire_list(&mut wire);
            list.parts = Some(wire::VocabularyParts { ready, total });
            Status::try_from(wire)
        };
        let most = u32::try_from(MAX_PARTS).unwrap();

        assert!(status(most, most).is_ok());
        assert!(matches!(
            status(1, most + 1),
            Err(ProtocolError::InvalidVocabularyCount("total parts", _))
        ));
        assert!(matches!(
            status(3, 2),
            Err(ProtocolError::InvalidVocabularyCount("ready parts", _))
        ));
    }

    #[test]
    fn an_add_word_outcome_round_trips_and_rejects_unspecified() {
        use aria_indexer::dictionary::AddWordOutcome;
        for added in [AddWordOutcome::Added, AddWordOutcome::AlreadyListed] {
            assert_eq!(
                AddWordOutcome::try_from(wire::AddWordResponse::from(added)).unwrap(),
                added
            );
        }
        assert!(matches!(
            AddWordOutcome::try_from(wire::AddWordResponse { outcome: 0 }),
            Err(ProtocolError::InvalidEnum { .. })
        ));
    }

    #[test]
    fn a_remove_word_outcome_round_trips_and_rejects_unspecified() {
        use aria_indexer::dictionary::RemoveWordOutcome;
        for removed in [RemoveWordOutcome::Removed, RemoveWordOutcome::NotListed] {
            assert_eq!(
                RemoveWordOutcome::try_from(wire::RemoveWordResponse::from(removed)).unwrap(),
                removed
            );
        }
        assert!(matches!(
            RemoveWordOutcome::try_from(wire::RemoveWordResponse { outcome: 0 }),
            Err(ProtocolError::InvalidEnum { .. })
        ));
    }

    #[test]
    fn project_choice_preserves_presence_and_rejects_invalid_paths() {
        use aria_settings::Directory;
        use aria_voice::dictation::ProjectChoice;
        for project in [
            ProjectChoice::Default,
            ProjectChoice::Off,
            ProjectChoice::Folder(Directory::new("/projects/aria".into()).unwrap()),
        ] {
            let request = DictationRequest {
                project,
                ..DictationRequest::new(StopMode::OnSilence)
            };
            assert_eq!(
                DictationRequest::try_from(wire::StartDictationRequest::from(request.clone()))
                    .unwrap(),
                request
            );
        }
        let disabled = wire::StartDictationRequest {
            project: Some(
                wire::start_dictation_request::Project::ProjectVocabularyDisabled(
                    wire::ProjectVocabularyDisabled {},
                ),
            ),
            stop_mode: wire::StopMode::OnSilence as i32,
            route: Some(wire::start_dictation_request::Route::Deliver(
                wire::DeliverRoute::default(),
            )),
            ..Default::default()
        };
        assert_eq!(
            DictationRequest::try_from(disabled).unwrap().project,
            ProjectChoice::Off
        );
        for path in ["relative", "/projects/../secret", "/project\0"] {
            let request = wire::StartDictationRequest {
                project: Some(wire::start_dictation_request::Project::ProjectDirectory(
                    path.into(),
                )),
                stop_mode: wire::StopMode::OnSilence as i32,
                route: Some(wire::start_dictation_request::Route::Deliver(
                    wire::DeliverRoute::default(),
                )),
                ..Default::default()
            };
            assert!(DictationRequest::try_from(request).is_err());
        }
        let patch = SettingsPatch {
            vocabulary_enabled: Some(false),
            vocabulary_dir: Some(None),
            ..Default::default()
        };
        assert_eq!(
            <(u64, SettingsPatch)>::try_from(wire::UpdateSettingsRequest::from((3, patch.clone())))
                .unwrap(),
            (3, patch)
        );
    }

    #[test]
    fn a_call_alert_names_only_an_app_whose_choice_can_be_stored() {
        for (id, stored) in [("us.zoom.xos", "us.zoom.xos"), ("My Game", "")] {
            let alert = CallAlert {
                id: 7,
                app: App {
                    id: id.to_owned(),
                    name: "Zoom".to_owned(),
                },
                site: None,
            };
            assert_eq!(wire::CallAlert::from(alert).application_id, stored);
        }
    }

    #[test]
    fn a_call_alert_says_its_calls_name_beside_its_apps() {
        for (site, call_name) in [(Some("Google Meet"), "Google Meet"), (None, "Brave")] {
            let alert = CallAlert {
                id: 7,
                app: App {
                    id: "com.brave.Browser".to_owned(),
                    name: "Brave".to_owned(),
                },
                site: site.map(Arc::from),
            };
            let sent = wire::CallAlert::from(alert.clone());
            assert_eq!(
                (sent.call_name.as_str(), sent.app_name.as_str()),
                (call_name, "Brave")
            );
            assert_eq!(CallAlert::from(sent), alert);
        }
        let older = CallAlert::from(wire::CallAlert {
            app_name: "Brave".to_owned(),
            ..Default::default()
        });
        assert_eq!(older.call_name(), "Brave");
    }

    #[test]
    fn only_a_session_that_follows_calls_starts_from_an_alert() {
        let decode = |follows_calls, call_alert| {
            SystemTranscriptionStart::try_from(wire::StartSystemTranscriptionRequest {
                follows_calls,
                call_alert,
                ..Default::default()
            })
            .map(|start| start.follows)
        };
        assert_eq!(decode(false, None).unwrap(), Follows::Everything);
        assert_eq!(decode(true, None).unwrap(), Follows::Calls);
        assert_eq!(decode(true, Some(7)).unwrap(), Follows::AlertedCall(7));
        assert!(matches!(
            decode(false, Some(7)),
            Err(ProtocolError::AlertWithoutCalls)
        ));
    }

    #[test]
    fn each_side_of_a_session_has_a_level_of_its_own() {
        let sent = |side| wire::Event::from(SideLevel { side, level: 0.25 }).payload;
        assert_eq!(
            sent(Side::Theirs),
            Some(wire::event::Payload::SystemAudioLevel(
                wire::SystemAudioLevel { level: 0.25 }
            ))
        );
        assert_eq!(
            sent(Side::Yours),
            Some(wire::event::Payload::SessionMicrophoneLevel(
                wire::SessionMicrophoneLevel { level: 0.25 }
            ))
        );
    }

    #[test]
    fn every_system_transcription_stage_survives_the_round_trip() {
        let stages = [
            SystemTranscriptionStage::FlowChanged(FlowSnapshot::from(wire::SessionFlow {
                session_id: "s".into(),
                ..Default::default()
            })),
            SystemTranscriptionStage::SegmentTranscribed {
                text: Arc::from("hello"),
                speaker: SegmentSpeaker::Tentative(Some(Arc::from("Speaker 1"))),
                at_seconds: 754,
                paragraph_join: Some(ParagraphJoin::Starts),
                line: Some(LinePlacement {
                    number: 7,
                    join: ParagraphJoin::TakesBackClosingMark,
                }),
            },
            SystemTranscriptionStage::SegmentTranscribed {
                text: Arc::from("hello"),
                speaker: SegmentSpeaker::Set(None),
                at_seconds: 0,
                paragraph_join: Some(ParagraphJoin::Continues),
                line: Some(LinePlacement {
                    number: 0,
                    join: ParagraphJoin::Continues,
                }),
            },
            SystemTranscriptionStage::SegmentTranscribed {
                text: Arc::from("hello"),
                speaker: SegmentSpeaker::Set(None),
                at_seconds: 0,
                paragraph_join: Some(ParagraphJoin::TakesBackClosingMark),
                line: Some(LinePlacement {
                    number: 0,
                    join: ParagraphJoin::Continues,
                }),
            },
            SystemTranscriptionStage::SegmentTranscribed {
                text: Arc::from("hello"),
                speaker: SegmentSpeaker::Set(None),
                at_seconds: 0,
                paragraph_join: None,
                line: None,
            },
            SystemTranscriptionStage::LinesRevised {
                from: 3,
                lines: Vec::from([
                    TranscriptLine {
                        at_seconds: 12,
                        label: Some(Arc::from("Speaker 2")),
                        text: Arc::from("No."),
                    },
                    TranscriptLine {
                        at_seconds: 13,
                        label: None,
                        text: Arc::from("Yes."),
                    },
                ]),
            },
            SystemTranscriptionStage::SpeakerMerged {
                from: Arc::from("Speaker 3"),
                into: Arc::from("Speaker 1"),
            },
            SystemTranscriptionStage::Started {
                transcript: Arc::from(std::path::Path::new("/tmp/transcript.txt")),
                speaker_model: SpeakerModel::Installed,
            },
            SystemTranscriptionStage::Started {
                transcript: Arc::from(std::path::Path::new("/tmp/transcript.txt")),
                speaker_model: SpeakerModel::Missing,
            },
            SystemTranscriptionStage::Stopped {
                reason: StopReason::Asked,
                transcript: Some(Arc::from(std::path::Path::new("/tmp/transcript.txt"))),
                entry: Some(7),
                note_pending: true,
                transcript_empty: false,
            },
            SystemTranscriptionStage::Stopped {
                reason: StopReason::AutoStop,
                transcript: None,
                entry: None,
                note_pending: false,
                transcript_empty: true,
            },
            SystemTranscriptionStage::Failed {
                code: RpcErrorCode::SystemTranscriptionPermissionDenied,
                transcript: None,
                entry: None,
            },
        ];

        for stage in stages {
            let stage = SessionStage {
                session_id: Arc::from("s"),
                stage,
            };
            let sent = wire::SystemTranscriptionEvent::from(stage.clone());

            assert_eq!(
                SessionStage::try_from(&sent).expect("the stage should decode"),
                stage
            );
        }
    }

    #[test]
    fn every_enrollment_stage_survives_the_round_trip() {
        let stages = [
            EnrollmentStage::Recording { index: 1, of: 5 },
            EnrollmentStage::SampleTaken { index: 5, of: 5 },
            EnrollmentStage::Enrolled,
            EnrollmentStage::Cancelled,
            EnrollmentStage::Failed(RpcErrorCode::SpeakerInconsistentSamples),
        ];

        for stage in stages {
            let sent = wire::SpeakerEvent::from(stage.clone());

            assert_eq!(
                EnrollmentStage::try_from(&sent).expect("the stage should decode"),
                stage
            );
        }
    }

    #[test]
    fn an_enrollment_request_round_trips_with_and_without_a_chosen_role() {
        for role in [None, Some(Role::Owner), Some(Role::Guest)] {
            let request = EnrollmentRequest {
                name: SpeakerName::new("ada").expect("the name is usable"),
                role,
                samples: 5,
                replace: true,
            };

            let sent = wire::EnrollSpeakerRequest::from(request.clone());

            assert_eq!(
                EnrollmentRequest::try_from(sent).expect("the request should decode"),
                request
            );
        }
    }

    #[test]
    fn an_enrolled_speaker_round_trips() {
        let speaker = EnrolledSpeaker {
            name: SpeakerName::new("ada").expect("the name is usable"),
            role: Role::Guest,
            enrolled_at: 1_700_000_000,
        };

        let sent = wire::EnrolledSpeaker::from(&speaker);

        assert_eq!(
            EnrolledSpeaker::try_from(&sent).expect("the speaker should decode"),
            speaker
        );
    }

    #[test]
    fn a_speaker_named_like_a_path_is_refused_rather_than_becoming_a_file() {
        let request = wire::EnrollSpeakerRequest {
            name: "../escape".to_owned(),
            role: 0,
            samples: 5,
            replace: false,
        };

        assert!(matches!(
            EnrollmentRequest::try_from(request),
            Err(ProtocolError::SpeakerName { .. })
        ));
    }

    #[test]
    fn a_role_the_daemon_never_sends_is_refused() {
        assert!(role(0).is_err(), "unspecified is a request, not an answer");
        assert!(role(99).is_err(), "an unknown role is not guessed at");
    }

    #[test]
    fn a_speak_request_round_trips_with_its_defaults_absent() {
        let request = SpeechRequest {
            text: SpeechText::new("hello there").expect("valid"),
            voice: Some(Voice::new("Samantha").expect("valid")),
            rate: Some(SpeakingRate::new(1.5).expect("valid")),
        };

        let decoded = SpeechRequest::try_from(wire::SpeakRequest::from(request.clone()))
            .expect("the request should decode");
        assert_eq!(decoded, request);

        let bare = wire::SpeakRequest {
            text: "hello".to_owned(),
            voice: None,
            rate: None,
        };
        let decoded = SpeechRequest::try_from(bare).expect("absent fields stay absent");
        assert_eq!(decoded.voice, None);
        assert_eq!(decoded.rate, None);
    }

    #[test]
    fn a_speak_request_with_unusable_fields_is_refused() {
        let empty = wire::SpeakRequest {
            text: "   ".to_owned(),
            voice: None,
            rate: None,
        };
        assert!(SpeechRequest::try_from(empty).is_err());

        let wild_rate = wire::SpeakRequest {
            text: "hello".to_owned(),
            voice: None,
            rate: Some(40.0),
        };
        assert!(SpeechRequest::try_from(wild_rate).is_err());
    }

    #[test]
    fn a_speech_outcome_round_trips() {
        for outcome in [SpeechOutcome::Spoken, SpeechOutcome::Stopped] {
            let decoded = SpeechOutcome::try_from(wire::SpeakResponse::from(outcome))
                .expect("the outcome should decode");
            assert_eq!(decoded, outcome);
        }
        assert!(SpeechOutcome::try_from(wire::SpeakResponse { outcome: 0 }).is_err());
    }

    #[test]
    fn an_unready_assistant_reaches_the_wire_with_its_fix() {
        let missing = wire::Assistant::from((
            AssistantId::Codex,
            AssistantStatus::NotInstalled {
                binary: "codex".into(),
            },
        ));
        assert_eq!(missing.status, wire::AssistantStatus::NotInstalled as i32);
        assert_eq!(missing.fix, "install the `codex` command");

        let unchecked = wire::Assistant::from((
            AssistantId::ClaudeCode,
            AssistantStatus::Unchecked(aria_assistant::chat::AssistantError::Timeout(
                std::time::Duration::from_secs(2),
            )),
        ));
        assert_eq!(unchecked.status, wire::AssistantStatus::Unchecked as i32);
        assert!(unchecked.fix.contains("deadline"), "{}", unchecked.fix);

        assert_eq!(error_code_to_wire(RpcErrorCode::AssistantSignedOut), 303);
        assert!(matches!(
            error_code_from_wire(303),
            Ok(RpcErrorCode::AssistantSignedOut)
        ));
        assert_eq!(error_code_to_wire(RpcErrorCode::PromptUnreadable), 304);
        assert!(matches!(
            error_code_from_wire(304),
            Ok(RpcErrorCode::PromptUnreadable)
        ));
        for (code, number) in [
            (RpcErrorCode::PromptMissing, 305),
            (RpcErrorCode::PromptsFull, 306),
            (RpcErrorCode::PromptWriteFailed, 307),
            (RpcErrorCode::ChatNameTaken, 308),
            (RpcErrorCode::PromptChanged, 309),
            (RpcErrorCode::AssistantChanged, 310),
        ] {
            assert_eq!(error_code_to_wire(code), number);
            assert_eq!(error_code_from_wire(number).expect("known"), code);
        }
    }

    #[test]
    fn an_unrecognized_code_survives_the_round_trip() {
        let future = 9_999;

        let decoded = error_code_from_wire(future).expect("an unknown code still names a failure");

        assert_eq!(decoded, RpcErrorCode::Unknown(future));
        assert_eq!(error_code_to_wire(decoded), future);
        assert_eq!(error_code_label(future), "unknown");
    }

    #[test]
    fn each_combo_keeps_its_modifier_on_the_wire() {
        for (combo, expected) in [
            (Combo::Shift, wire::ShortcutCombo::Shift),
            (Combo::Command, wire::ShortcutCombo::Command),
        ] {
            assert_eq!(
                wire::Event::from(combo).payload,
                Some(wire::event::Payload::Hotkey(wire::HotkeyEvent {
                    combo: expected.into(),
                })),
                "{combo:?}"
            );
        }
    }

    #[test]
    fn prompts_round_trip_and_need_their_kind() {
        let prompts = Prompts::new(vec![
            Prompt::new(
                PromptId::new("7f3c2a90").expect("id"),
                "Polish".to_owned(),
                PromptKind::Compose,
                "/prompts/polish.md".into(),
                true,
                Some(
                    Chord::new(
                        0,
                        Modifiers {
                            control: true,
                            ..Modifiers::default()
                        },
                    )
                    .expect("chord"),
                ),
            )
            .expect("prompt"),
        ])
        .expect("prompts");

        let decoded = Prompts::try_from(wire::Prompts::from(&prompts)).expect("decodes");
        assert_eq!(decoded, prompts);

        let mut wire = wire::Prompts::from(&prompts);
        wire.entries[0].file = "relative.md".to_owned();
        assert!(matches!(
            Prompts::try_from(wire),
            Err(ProtocolError::InvalidPrompt(_))
        ));
        let mut wire = wire::Prompts::from(&prompts);
        wire.entries[0].kind = wire::PromptKind::Unspecified as i32;
        assert!(matches!(
            Prompts::try_from(wire),
            Err(ProtocolError::InvalidEnum {
                field: "prompt kind",
                ..
            })
        ));
    }

    #[test]
    fn a_saved_prompt_needs_a_name_a_kind_and_an_absolute_file() {
        let request = |name: &str, file: Option<&str>| wire::SavePromptRequest {
            id: None,
            name: Some(name.to_owned()),
            kind: wire::PromptKind::Compose as i32,
            file: file.map(str::to_owned),
            instructions: Some("Three bullets.".to_owned()),
            expected: None,
        };

        assert!(matches!(
            PromptDraft::try_from(request(" \n", None)),
            Err(ProtocolError::InvalidPrompt(PromptError::Name))
        ));
        assert!(matches!(
            PromptDraft::try_from(request("Summary", Some("notes/summary.md"))),
            Err(ProtocolError::InvalidPrompt(PromptError::File))
        ));
        let mut unspecified = request("Summary", None);
        unspecified.kind = wire::PromptKind::Unspecified as i32;
        assert!(matches!(
            PromptDraft::try_from(unspecified),
            Err(ProtocolError::InvalidEnum {
                field: "prompt kind",
                ..
            })
        ));
        let mut blank = request("Summary", None);
        blank.instructions = Some(" ".to_owned());
        assert!(matches!(
            PromptDraft::try_from(blank),
            Err(ProtocolError::InvalidInstructions(_))
        ));

        let mut unnamed = request("unused", None);
        unnamed.name = None;
        assert!(matches!(
            PromptDraft::try_from(unnamed.clone()),
            Err(ProtocolError::MissingBody(_))
        ));
        let mut empty = request("Summary", None);
        empty.instructions = None;
        assert!(matches!(
            PromptDraft::try_from(empty),
            Err(ProtocolError::MissingBody("instructions"))
        ));

        unnamed.file = Some("/notes/summary.md".to_owned());
        unnamed.instructions = None;
        assert!(matches!(
            PromptDraft::try_from(unnamed).expect("decodes"),
            PromptDraft::New {
                kind: PromptKind::Compose,
                source: NewSource::Chosen {
                    name: None,
                    instructions: None,
                    ..
                },
            }
        ));

        let draft =
            PromptDraft::try_from(request("Summary", Some("/notes/summary.md"))).expect("decodes");
        let PromptDraft::New {
            kind,
            source: NewSource::Chosen { file, name, .. },
        } = draft
        else {
            panic!("a request with no ID is a new prompt: {draft:?}");
        };
        assert_eq!(name.as_deref(), Some("Summary"));
        assert_eq!(kind, PromptKind::Compose);
        assert_eq!(file, std::path::Path::new("/notes/summary.md"));

        let mut edit = request("Summary", None);
        edit.id = Some("polish".to_owned());
        edit.instructions = None;
        assert!(matches!(
            PromptDraft::try_from(edit).expect("decodes"),
            PromptDraft::Edit {
                kind: Some(PromptKind::Compose),
                file: None,
                instructions: None,
                ..
            }
        ));

        let decode = |expected| {
            let mut request = request("Summary", Some("/notes/summary.md"));
            request.expected = Some(expected);
            PromptDraft::try_from(request).map(|draft| match draft {
                PromptDraft::New {
                    source: NewSource::Chosen { instructions, .. },
                    ..
                } => instructions.and_then(|replacement| replacement.expected),
                other => panic!("a request with a file and no ID names it: {other:?}"),
            })
        };
        let text = |text: String| wire::save_prompt_request::Expected::ExpectedInstructions(text);
        let missing = wire::save_prompt_request::Expected::ExpectedMissing;
        assert_eq!(
            decode(missing(true)).expect("decodes"),
            Some(PromptContents::Missing)
        );
        for held in ["", "Two bullets.\n"] {
            assert_eq!(
                decode(text(held.to_owned())).expect("decodes"),
                Some(PromptContents::Instructions(held.to_owned()))
            );
        }
        assert!(matches!(
            decode(text("a".repeat(16 * 1024 + 1))),
            Err(ProtocolError::InvalidInstructions(_))
        ));
        assert!(matches!(
            decode(missing(false)),
            Err(ProtocolError::MissingBody(_))
        ));
    }

    #[test]
    fn a_prompt_is_read_by_its_id_or_an_absolute_file() {
        let request = |source| wire::GetPromptRequest {
            source: Some(source),
        };

        assert_eq!(
            PromptSource::try_from(request(wire::get_prompt_request::Source::PromptId(
                "polish".to_owned()
            )))
            .expect("decodes"),
            PromptSource::Stored(PromptId::new("polish").expect("id"))
        );
        assert_eq!(
            PromptSource::try_from(request(wire::get_prompt_request::Source::File(
                "/notes/polish.md".to_owned()
            )))
            .expect("decodes"),
            PromptSource::File("/notes/polish.md".into())
        );
        assert!(matches!(
            PromptSource::try_from(request(wire::get_prompt_request::Source::File(
                "notes/polish.md".to_owned()
            ))),
            Err(ProtocolError::InvalidPrompt(PromptError::File))
        ));
        assert!(matches!(
            PromptSource::try_from(request(wire::get_prompt_request::Source::PromptId(
                String::new()
            ))),
            Err(ProtocolError::InvalidPrompt(PromptError::Id))
        ));
        assert!(matches!(
            PromptSource::try_from(wire::GetPromptRequest { source: None }),
            Err(ProtocolError::MissingBody(_))
        ));
    }

    #[test]
    fn a_removal_needs_a_prompt_id() {
        let request = |id: &str| wire::RemovePromptRequest { id: id.to_owned() };

        assert_eq!(
            PromptId::try_from(request("polish")).expect("decodes"),
            PromptId::new("polish").expect("id")
        );
        assert!(matches!(
            PromptId::try_from(request("")),
            Err(ProtocolError::InvalidPrompt(PromptError::Id))
        ));
    }

    #[test]
    fn a_delivery_needs_text_within_its_limit_and_a_mode() {
        let call = |text: String, mode: wire::OutputMode| {
            DeliverCall::try_from(wire::DeliverRequest {
                text,
                application_id: String::new(),
                output_mode: mode as i32,
            })
        };

        assert!(call(" ".into(), wire::OutputMode::Insert).is_err());
        assert!(call("hi".into(), wire::OutputMode::Unspecified).is_err());
        let limit = aria_platform::delivery::MAX_TEXT_BYTES;
        assert!(call("x".repeat(limit), wire::OutputMode::Insert).is_ok());
        assert!(call("x".repeat(limit + 1), wire::OutputMode::Insert).is_err());
        let call = call("hi".into(), wire::OutputMode::Copy).expect("valid");
        assert_eq!(call.output_mode, OutputMode::Copy);
        assert_eq!(call.application, None);
    }

    fn run_prompt_request() -> wire::RunPromptRequest {
        wire::RunPromptRequest {
            input: Some(wire::run_prompt_request::Input::Text("hi".to_owned())),
            prompt: Some(wire::run_prompt_request::Prompt::PromptId("p".to_owned())),
            ..Default::default()
        }
    }

    #[test]
    fn a_prompt_call_needs_words_a_prompt_id_and_at_most_a_real_app() {
        let call = |text: &str, id: &str, app: &str| {
            PromptCall::try_from(wire::RunPromptRequest {
                input: Some(wire::run_prompt_request::Input::Text(text.to_owned())),
                prompt: Some(wire::run_prompt_request::Prompt::PromptId(id.to_owned())),
                application_id: app.to_owned(),
                tap_cancels: false,
                escape_cancels: false,
                output_mode: Some(wire::OutputMode::InsertOrCopy as i32),
            })
        };
        assert!(matches!(
            call(" ", "p", ""),
            Err(ProtocolError::EmptyPrompt)
        ));
        assert!(call("hi", "../p", "").is_err());
        assert!(call("hi", "p", "not an app").is_err());
        assert_eq!(call("hi", "p", "").expect("valid").application, None);
        assert!(
            call("hi", "p", "com.apple.Notes")
                .expect("valid")
                .application
                .is_some()
        );
        let typing_nothing = |app: &str| {
            PromptCall::try_from(wire::RunPromptRequest {
                application_id: app.to_owned(),
                ..run_prompt_request()
            })
        };
        assert_eq!(typing_nothing("").expect("valid").output_mode, None);
        assert!(typing_nothing("com.apple.Notes").is_err());
    }

    #[test]
    fn a_prompt_call_runs_a_stored_prompt_or_one_off_instructions_a_run_would_take() {
        let call = |prompt| {
            PromptCall::try_from(wire::RunPromptRequest {
                input: Some(wire::run_prompt_request::Input::HistoryEntryId(7)),
                prompt,
                ..run_prompt_request()
            })
        };
        let instructions =
            |text: String| Some(wire::run_prompt_request::Prompt::Instructions(text));

        assert_eq!(
            call(instructions("List the action items.".into()))
                .expect("valid")
                .prompt,
            PromptChoice::OneOff(Instructions::new("List the action items.".into()).unwrap())
        );
        assert!(matches!(
            call(instructions(" \n".into())),
            Err(ProtocolError::InvalidInstructions(_))
        ));
        assert!(matches!(
            call(instructions("a".repeat(16 * 1024 + 1))),
            Err(ProtocolError::InvalidInstructions(_))
        ));
        assert!(matches!(
            call(None),
            Err(ProtocolError::MissingBody("prompt"))
        ));
    }

    #[test]
    fn a_prompt_result_round_trips() {
        let result = PromptResult {
            id: 3,
            created_at_ms: 1_700_000_000_000,
            prompt_name: "Summary".to_owned(),
            text: "- one\n- two".to_owned(),
        };

        assert_eq!(
            PromptResult::try_from(wire::PromptResult::from(result.clone())).unwrap(),
            result
        );
    }

    #[test]
    fn a_prompt_call_round_trips() {
        for call in [
            PromptCall {
                input: PromptInput::Entry(7),
                prompt: PromptChoice::Stored(PromptId::new("summary").unwrap()),
                application: None,
                tap_cancels: false,
                escape_cancels: false,
                output_mode: None,
            },
            PromptCall {
                input: PromptInput::Text("we met on Friday".to_owned()),
                prompt: PromptChoice::OneOff(
                    Instructions::new("List the action items.".into()).unwrap(),
                ),
                application: Some(ApplicationId::new("com.apple.mail".to_owned()).unwrap()),
                tap_cancels: true,
                escape_cancels: true,
                output_mode: Some(OutputMode::Copy),
            },
            PromptCall {
                input: PromptInput::Entry(7),
                prompt: PromptChoice::BuiltInNote,
                application: None,
                tap_cancels: false,
                escape_cancels: false,
                output_mode: None,
            },
        ] {
            let decoded =
                PromptCall::try_from(wire::RunPromptRequest::from(call.clone())).expect("decodes");
            assert_eq!(decoded, call);
        }
    }

    #[test]
    fn a_prompt_runs_on_a_real_history_entry_or_nothing() {
        let on = |input| {
            PromptCall::try_from(wire::RunPromptRequest {
                input,
                ..run_prompt_request()
            })
        };
        assert_eq!(
            on(Some(wire::run_prompt_request::Input::HistoryEntryId(7)))
                .expect("valid")
                .input,
            PromptInput::Entry(7)
        );
        assert!(on(Some(wire::run_prompt_request::Input::HistoryEntryId(0))).is_err());
        assert!(matches!(on(None), Err(ProtocolError::EmptyPrompt)));
    }

    #[test]
    fn a_hotkey_round_trips_and_needs_a_chord_with_a_modifier() {
        use wire::shortcut::Binding;
        let chord = wire::Chord {
            key_code: 13,
            control: true,
            option: false,
            shift: true,
            command: false,
        };
        for binding in [
            Some(Binding::Chord(chord)),
            Some(Binding::Combo(wire::ShortcutCombo::Command.into())),
            None,
        ] {
            let hotkey = Option::<Shortcut>::try_from(wire::Shortcut { binding }).expect("decodes");
            assert_eq!(wire::Shortcut::from(hotkey).binding, binding);
        }
        let cleared = SettingsPatch::try_from(wire::SettingsPatch {
            ask_shortcut: Some(wire::Shortcut::default()),
            ..Default::default()
        })
        .expect("decodes");
        assert_eq!(cleared.ask_shortcut, Some(None));
        assert!(matches!(
            Option::<Shortcut>::try_from(wire::Shortcut {
                binding: Some(Binding::Combo(wire::ShortcutCombo::Unspecified.into())),
            }),
            Err(ProtocolError::InvalidEnum {
                field: "hotkey combo",
                ..
            })
        ));

        let bare = wire::Chord {
            control: false,
            shift: false,
            ..chord
        };
        assert!(Chord::try_from(bare).is_err());
        let absurd = wire::Chord {
            key_code: u32::from(u16::MAX) + 1,
            ..chord
        };
        assert!(matches!(
            Chord::try_from(absurd),
            Err(ProtocolError::ChordKeyCode(_))
        ));
    }

    #[test]
    fn system_transcription_output_requires_an_absolute_path() {
        let decode = |path: Option<&str>| {
            SystemTranscriptionStart::try_from(wire::StartSystemTranscriptionRequest {
                transcript_path: path.map(str::to_owned),
                explained_version: Some(1),
                follows_calls: false,
                call_alert: None,
                shows_recording: false,
                person_started: false,
            })
            .map(|start| start.output)
        };
        assert_eq!(decode(None).unwrap(), None);
        assert_eq!(
            decode(Some("/tmp/transcript.txt")).unwrap(),
            Some("/tmp/transcript.txt".into())
        );
        for path in ["", "notes/transcript.txt", "/tmp/transcript\0.txt"] {
            assert!(matches!(
                decode(Some(path)),
                Err(ProtocolError::InvalidTranscriptPath)
            ));
        }
    }

    #[test]
    fn only_a_client_that_vouches_for_the_person_gives_notice_of_the_recording() {
        let notice = |explained_version, shows_recording, person_started| {
            SystemTranscriptionStart::try_from(wire::StartSystemTranscriptionRequest {
                explained_version,
                shows_recording,
                person_started,
                ..Default::default()
            })
            .unwrap()
            .notice
        };
        assert_eq!(notice(None, false, false), RecordingNotice::Missing);
        assert_eq!(notice(None, false, true), RecordingNotice::SeenBefore);
        assert_eq!(notice(None, true, true), RecordingNotice::OnScreen);
        assert_eq!(notice(Some(2), true, true), RecordingNotice::Explained(2));
    }

    #[test]
    fn an_unsaved_transcript_exports_only_to_an_absolute_path() {
        let decode = |destination: &str| {
            <(String, std::path::PathBuf)>::try_from(wire::ExportUnsavedTranscriptRequest {
                name: "2026-11-25T10-00-00Z-1a2b3c4d.txt".into(),
                destination: destination.into(),
            })
        };
        assert_eq!(
            decode("/tmp/meeting.txt").unwrap(),
            (
                "2026-11-25T10-00-00Z-1a2b3c4d.txt".into(),
                "/tmp/meeting.txt".into()
            )
        );
        assert!(matches!(
            decode("notes/meeting.txt"),
            Err(ProtocolError::InvalidTranscriptPath)
        ));
    }

    #[test]
    fn an_older_client_discards_whatever_text_an_unsaved_transcript_has() {
        let decode = |copied_sha256: Option<Vec<u8>>| {
            <(String, Option<CopiedText>)>::try_from(wire::DiscardUnsavedTranscriptRequest {
                name: "a.txt".into(),
                copied_sha256,
            })
        };
        assert_eq!(decode(None).unwrap(), ("a.txt".into(), None));
        assert_eq!(
            decode(Some(vec![7; 32])).unwrap().1,
            Some(CopiedText([7; 32]))
        );
        for length in [0, 31, 33] {
            assert!(matches!(
                decode(Some(vec![7; length])),
                Err(ProtocolError::InvalidCopiedText)
            ));
        }
    }

    #[test]
    fn a_chat_target_round_trips_and_an_empty_one_is_refused() {
        let target = ChatTarget {
            workdir: "/tmp".into(),
            assistant_id: AssistantId::ClaudeCode,
        };

        let decoded = ChatTarget::try_from(wire::ResolveChatTargetResponse::from(target.clone()))
            .expect("the target should decode");

        assert_eq!(decoded, target);
        assert!(
            ChatTarget::try_from(wire::ResolveChatTargetResponse {
                workdir: String::new(),
                assistant_id: wire::AssistantId::ClaudeCode as i32,
            })
            .is_err()
        );
    }

    #[test]
    fn every_hotkey_state_survives_the_wire() {
        for state in [
            None,
            Some(HotkeyState::Armed),
            Some(HotkeyState::AwaitingPermission),
            Some(HotkeyState::AwaitingListenAccess),
            Some(HotkeyState::Refused),
            Some(HotkeyState::KeyUnavailable),
        ] {
            let response = wire::GetHotkeyStatusResponse::from(state);
            assert_eq!(hotkey_state(&response), state);
        }
    }

    #[test]
    fn a_hotkey_state_newer_than_this_build_reads_as_unknown() {
        let response = wire::GetHotkeyStatusResponse { state: 99 };

        assert_eq!(hotkey_state(&response), None);
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use aria_voice::history::{HistoryEntry, HistoryPage, HistoryQuery};
    use aria_voice::stt::Language;

    fn entry() -> HistoryEntry {
        HistoryEntry {
            id: 42,
            title: None,
            content: aria_voice::history::HistoryContent::Dictation(
                aria_voice::history::DictationContent {
                    language: "en".to_owned(),
                    engine: String::new(),
                    own_voice_only: false,
                    audio: aria_voice::history::AudioAvailability::Available {
                        expires_at_ms: 2_000,
                    },
                    recording_issue: None,
                    retrying: false,
                },
            ),
            created_at_ms: 1_000,
            duration_ms: None,
            source: aria_voice::history::HistorySource::Local,
            application: None,
            project: None,
            text: "界".repeat(200),
            complete: false,
            result_count: 0,
            status: aria_voice::history::HistoryStatus::TranscriptionFailed,
            error: None,
            warning: None,
            deletion_pending: false,
        }
    }

    #[test]
    fn history_requests_reject_unbounded_queries_and_invalid_ids() {
        for (query, before_id, limit) in [
            ("é".repeat(129), None, 10),
            (String::new(), Some(0), 10),
            (String::new(), Some(u64::MAX), 10),
            (String::new(), None, 0),
            (String::new(), None, 101),
        ] {
            assert!(
                HistoryQuery::try_from(wire::ListHistoryRequest {
                    section: None,
                    query,
                    before_id,
                    limit,
                    collapse_chats: false,
                })
                .is_err()
            );
        }
        assert!(
            HistoryQuery::try_from(wire::ListHistoryRequest {
                section: None,
                query: "a_%".to_owned(),
                before_id: Some(2),
                limit: 100,
                collapse_chats: false,
            })
            .is_ok()
        );
        let section_filter = |section| wire::ListHistoryRequest {
            section,
            limit: 10,
            ..Default::default()
        };
        assert!(
            HistoryQuery::try_from(section_filter(Some(
                wire::HistorySection::Unspecified as i32
            )))
            .is_err()
        );
        assert!(HistoryQuery::try_from(section_filter(Some(99))).is_err());
        assert_eq!(
            HistoryQuery::try_from(section_filter(Some(
                wire::HistorySection::SystemTranscription as i32
            )))
            .unwrap()
            .section,
            Some(aria_voice::history::HistorySection::SystemTranscription)
        );
        assert_eq!(
            HistoryQuery::try_from(section_filter(None))
                .unwrap()
                .section,
            None
        );
        assert!(history_id(0).is_err());
        assert!(history_id(u64::MAX).is_err());
    }

    #[test]
    fn an_entry_keeps_its_project_folder_across_the_wire() {
        let mut entry = entry();
        entry.project = Some("/Users/me/code/aria".into());

        let wire = wire::HistoryEntry::from(entry.clone());

        assert_eq!(
            wire.project_directory.as_deref(),
            Some("/Users/me/code/aria")
        );
        assert_eq!(HistoryEntry::try_from(wire).unwrap().project, entry.project);
    }

    #[test]
    fn list_cuts_a_chat_reply_as_it_cuts_the_question() {
        let mut entry = entry();
        entry.content = aria_voice::history::HistoryContent::Ask {
            reply: Some("é".repeat(300)),
            chat: None,
        };
        let page = aria_voice::history::HistoryPage {
            entries: vec![entry],
            next_before_id: None,
            warning: None,
        };

        let listed = wire::ListHistoryResponse::from(page);

        let Some(wire::history_entry::Details::Reply(reply)) = &listed.entries[0].details else {
            panic!("a chat lists its reply");
        };
        assert_eq!(reply.len(), 512);
    }

    #[test]
    fn an_ask_with_no_reply_crosses_the_wire_as_an_empty_one_older_apps_can_read() {
        use aria_voice::history::HistoryContent;
        let unanswered = HistoryEntry {
            content: HistoryContent::Ask {
                reply: None,
                chat: None,
            },
            error: Some(RpcFailure::new(RpcErrorCode::AssistantTimeout, "timeout")),
            ..entry()
        };

        let wire = wire::HistoryEntry::from(unanswered.clone());

        assert_eq!(
            wire.details,
            Some(wire::history_entry::Details::Reply(String::new()))
        );
        assert_eq!(
            HistoryEntry::try_from(wire).unwrap().content,
            unanswered.content
        );
    }

    #[test]
    fn an_ask_entry_keeps_its_chat_across_the_wire_and_a_bad_chat_is_refused() {
        use aria_voice::history::HistoryContent;
        let mut ask = entry();
        ask.content = HistoryContent::Ask {
            reply: Some("Friday.".to_owned()),
            chat: Some(ChatKey {
                assistant_id: AssistantId::Codex,
                name: ChatName::new("first").expect("a valid name"),
            }),
        };

        let wire = wire::HistoryEntry::from(ask.clone());
        assert_eq!(
            HistoryEntry::try_from(wire.clone()).unwrap().content,
            ask.content
        );
        let sent = wire.chat.clone().expect("an ask sends its chat");
        for bad in [
            wire::ChatKey {
                assistant_id: wire::AssistantId::Unspecified as i32,
                ..sent.clone()
            },
            wire::ChatKey {
                name: " ".to_owned(),
                ..sent
            },
        ] {
            assert!(
                HistoryEntry::try_from(wire::HistoryEntry {
                    chat: Some(bad),
                    ..wire.clone()
                })
                .is_err()
            );
        }
        let dictation = wire::HistoryEntry {
            chat: Some(sent),
            ..wire::HistoryEntry::from(entry())
        };
        assert!(HistoryEntry::try_from(dictation).is_err());
    }

    #[test]
    fn a_chat_read_needs_its_key_and_one_to_ten_asks() {
        let chat = wire::ChatKey {
            assistant_id: wire::AssistantId::ClaudeCode as i32,
            name: "first".to_owned(),
        };
        let read = |limit, before_id| wire::GetChatRequest {
            chat: Some(chat.clone()),
            before_id,
            limit,
        };

        let query = ChatQuery::try_from(read(10, Some(7))).unwrap();
        assert_eq!((query.limit, query.before_id), (10, Some(7)));
        assert_eq!(query.chat.name.as_str(), "first");
        for bad in [
            read(0, None),
            read(11, None),
            read(1, Some(0)),
            wire::GetChatRequest {
                chat: None,
                ..read(1, None)
            },
        ] {
            assert!(ChatQuery::try_from(bad).is_err());
        }
    }

    #[test]
    fn a_clients_chat_requests_round_trip_and_a_bad_cursor_is_refused() {
        let chat = || ChatKey {
            assistant_id: AssistantId::Codex,
            name: ChatName::new("first").expect("a valid name"),
        };

        let query = ChatQuery::try_from(wire::GetChatRequest::from(ChatQuery {
            chat: chat(),
            before_id: Some(7),
            limit: 10,
        }))
        .unwrap();
        assert_eq!(
            (query.chat, query.before_id, query.limit),
            (chat(), Some(7), 10)
        );
        let trip = ChatName::new("Trip").expect("a valid name");
        let (renamed, name) =
            <(ChatKey, ChatName)>::try_from(wire::RenameChatRequest::from((chat(), &trip)))
                .unwrap();
        assert_eq!((renamed, name), (chat(), trip));
        assert_eq!(
            ChatKey::try_from(wire::RenameChatResponse::from(chat())).unwrap(),
            chat()
        );
        assert_eq!(
            ChatKey::try_from(wire::DeleteChatRequest::from(chat())).unwrap(),
            chat()
        );

        let page = |next_before_id| wire::GetChatResponse {
            entries: vec![entry().into()],
            next_before_id,
            quote: Some("the notes".to_owned()),
            transcript_entry_id: Some(7),
        };
        let read = ChatPage::try_from(page(Some(5))).unwrap();
        assert_eq!((read.entries.len(), read.next_before_id), (1, Some(5)));
        assert_eq!(read.quote.as_ref().map(Quote::as_str), Some("the notes"));
        assert_eq!(read.transcript, Some(7));
        assert!(
            ChatPage::try_from(wire::GetChatResponse {
                quote: Some(" ".to_owned()),
                ..page(None)
            })
            .is_err(),
            "a blank quote is refused"
        );
        for cursor in [0, i64::MAX as u64 + 1] {
            assert!(ChatPage::try_from(page(Some(cursor))).is_err());
        }
    }

    #[test]
    fn a_mac_audio_entry_carries_its_transcript_and_needs_one() {
        use aria_voice::history::{HistoryContent, TranscriptRead};
        let mut entry = entry();
        entry.content = HistoryContent::SystemTranscription {
            transcript: "/home/me/.aria/transcripts/a.txt".into(),
            read: Some(TranscriptRead::Truncated),
        };

        let wire = wire::HistoryEntry::from(entry.clone());
        assert_eq!(
            HistoryEntry::try_from(wire.clone()).unwrap().content,
            entry.content
        );
        let without = wire::HistoryEntry {
            details: None,
            ..wire.clone()
        };
        assert!(HistoryEntry::try_from(without).is_err());

        let before_sections = wire::HistoryEntry {
            section: wire::HistorySection::Unspecified as i32,
            details: None,
            ..wire.clone()
        };
        assert!(matches!(
            HistoryEntry::try_from(before_sections).unwrap().content,
            HistoryContent::Dictation(_)
        ));
        let unspecified_with_details = wire::HistoryEntry {
            section: wire::HistorySection::Unspecified as i32,
            ..wire
        };
        assert!(HistoryEntry::try_from(unspecified_with_details).is_err());
    }

    #[test]
    fn a_rename_needs_an_id_and_a_title_that_isnt_blank() {
        type Rename = (u64, Option<aria_voice::history::Title>);
        let rename = |id, title: Option<&str>| {
            Rename::try_from(wire::RenameHistoryRequest {
                id,
                title: title.map(str::to_owned),
            })
        };

        assert!(rename(0, Some("Plan")).is_err());
        assert!(rename(7, Some("  ")).is_err());
        assert_eq!(rename(7, None).unwrap(), (7, None));
        let (_, title) = rename(7, Some(" Plan ")).unwrap();
        assert_eq!(title.unwrap().as_str(), "Plan");
    }

    #[test]
    fn a_chat_rename_needs_its_key_and_a_valid_name() {
        let first = wire::ChatKey {
            assistant_id: wire::AssistantId::ClaudeCode as i32,
            name: "first".to_owned(),
        };
        let rename = |chat: Option<wire::ChatKey>, name: &str| {
            <(ChatKey, ChatName)>::try_from(wire::RenameChatRequest {
                chat,
                name: name.to_owned(),
            })
        };

        let (chat, name) = rename(Some(first.clone()), " Trip ").unwrap();
        assert_eq!(chat.name.as_str(), "first");
        assert_eq!(name.as_str(), "Trip");
        let unspecified = wire::ChatKey {
            assistant_id: wire::AssistantId::Unspecified as i32,
            ..first.clone()
        };
        assert!(matches!(
            rename(None, "Trip"),
            Err(ProtocolError::MissingBody("chat"))
        ));
        assert!(rename(Some(unspecified), "Trip").is_err());
        for name in ["", "  ", "two\nlines", "/Users/me/proj"] {
            assert!(
                matches!(
                    rename(Some(first.clone()), name),
                    Err(ProtocolError::InvalidChatName(_))
                ),
                "{name:?}"
            );
        }
    }

    #[test]
    fn history_retry_options_are_validated_and_successful_audio_is_retryable() {
        let request = wire::RegenerateHistoryRequest {
            id: 42,
            engine_id: Some("whisper".into()),
            language: Some("auto".into()),
        };
        let (id, options) = <(u64, aria_voice::history::RetryOptions)>::try_from(request).unwrap();
        assert_eq!(id, 42);
        assert_eq!(options.engine.as_deref(), Some("whisper"));
        assert_eq!(options.language, Some(Language::Automatic));
        for (engine, language) in [(Some("unknown"), None), (Some(""), None), (None, Some(""))] {
            assert!(
                <(u64, aria_voice::history::RetryOptions)>::try_from(
                    wire::RegenerateHistoryRequest {
                        id: 42,
                        engine_id: engine.map(str::to_owned),
                        language: language.map(str::to_owned),
                    }
                )
                .is_err()
            );
        }
        let mut original = entry();
        original.status = aria_voice::history::HistoryStatus::Success;
        let encoded = wire::HistoryEntry::from(original);
        assert!(encoded.can_regenerate);
        let decoded = HistoryEntry::try_from(encoded.clone()).unwrap();
        assert_eq!(decoded.status, aria_voice::history::HistoryStatus::Success);
        assert_eq!(
            decoded.audio(),
            aria_voice::history::AudioAvailability::Available {
                expires_at_ms: 2_000
            }
        );
        for audio in [
            wire::HistoryAudioAvailability::Unavailable,
            wire::HistoryAudioAvailability::Expired,
        ] {
            let mut unexpected_expiry = encoded.clone();
            unexpected_expiry.audio_availability = audio as i32;
            assert!(HistoryEntry::try_from(unexpected_expiry).is_err());
        }
        let mut missing_expiry = encoded;
        missing_expiry.audio_expire_time = None;
        assert!(HistoryEntry::try_from(missing_expiry).is_err());
    }

    #[test]
    fn a_time_before_the_epoch_or_a_negative_span_is_refused() {
        let encoded = wire::HistoryEntry::from(entry());
        let mut before_epoch = encoded.clone();
        before_epoch.create_time = Some(prost_types::Timestamp {
            seconds: -1,
            nanos: 0,
        });
        assert!(HistoryEntry::try_from(before_epoch).is_err());
        let mut negative = encoded.clone();
        negative.duration = Some(prost_types::Duration {
            seconds: -1,
            nanos: 0,
        });
        assert!(HistoryEntry::try_from(negative).is_err());
        let mut undated = encoded;
        undated.create_time = None;
        assert!(HistoryEntry::try_from(undated).is_err());
    }

    #[test]
    fn history_keeps_recording_issues_separate_from_storage_warnings() {
        let mut affected = entry();
        affected.dictation_mut().unwrap().recording_issue = Some(RecordingIssue::Gap);
        affected.warning = Some("Audio unavailable.".into());
        let mut interrupted = entry();
        interrupted.id += 1;
        interrupted.dictation_mut().unwrap().recording_issue = Some(RecordingIssue::Truncated);
        let mut unaffected = entry();
        unaffected.id += 2;
        let page = wire::ListHistoryResponse::from(HistoryPage {
            entries: vec![affected, interrupted, unaffected],
            next_before_id: None,
            warning: None,
        });
        let bytes = page.encode_to_vec();
        let page =
            HistoryPage::try_from(wire::ListHistoryResponse::decode(bytes.as_slice()).unwrap())
                .unwrap();
        assert_eq!(page.warning, None);
        let [affected, interrupted, unaffected] = page.entries.as_slice() else {
            panic!("history must return all three dictations");
        };
        assert_eq!(affected.warning.as_deref(), Some("Audio unavailable."));
        assert_eq!(
            affected.dictation().unwrap().recording_issue,
            Some(RecordingIssue::Gap)
        );
        assert_eq!(interrupted.warning, None);
        assert_eq!(
            interrupted.dictation().unwrap().recording_issue,
            Some(RecordingIssue::Truncated)
        );
        assert_eq!(unaffected.dictation().unwrap().recording_issue, None);
    }

    #[test]
    fn an_unknown_recording_issue_does_not_hide_the_history_entry() {
        let mut wire = wire::HistoryEntry::from(entry());
        wire.details = Some(wire::history_entry::Details::RecordingIssue(42));
        let decoded = HistoryEntry::try_from(wire).unwrap();
        assert_eq!(decoded.text, entry().text);
        assert_eq!(decoded.dictation().unwrap().recording_issue, None);
    }

    #[test]
    fn history_pages_bound_utf8_previews_and_keep_full_text_separate() {
        let mut original = entry();
        original.project = Some("/private/project".into());
        original.dictation_mut().unwrap().own_voice_only = true;
        let full = wire::HistoryEntry::from(original.clone());
        assert_eq!(full.text.len(), 600);
        assert!(full.can_regenerate);
        let page = wire::ListHistoryResponse::from(HistoryPage {
            entries: vec![original],
            next_before_id: Some(42),
            warning: None,
        });
        assert_eq!(page.entries[0].text.len(), 510);
        assert_eq!(page.entries[0].id, 42);
        let mut busy = entry();
        busy.dictation_mut().unwrap().retrying = true;
        assert!(!wire::HistoryEntry::from(busy).can_regenerate);
    }
}
