//! Daemon runtime, RPC server, and session ownership.
//!
//! One import point for both roles: hosts run a [`Daemon`], clients open a
//! [`DaemonSession`] or watch an [`EventStream`].

pub mod config;

mod assembly;
mod capture;
mod chat;
mod context;
mod dictation;
mod executable;
pub mod guided;
mod history;
mod host;
mod hosted;
mod hotkey;
mod inference;
#[cfg(test)]
mod live_keys;
mod log;
mod memory;
mod microphone;
mod operation;
mod phone;
mod records;
pub(crate) mod relay;
mod secret;
mod server;
mod service;
mod session;
mod settings;
#[cfg(target_os = "macos")]
mod shell;
mod shutdown;
mod speaker;
mod speech;
mod stats;
mod storage;
mod subscriptions;
mod system_transcription;
mod tasks;
#[cfg(test)]
mod testing;
mod vocabulary;
mod wake;

pub use assembly::DaemonError;
pub use dictation::DictationInitializationError;
pub use executable::ExecutableState;
pub use host::{
    Daemon, DaemonBuilder, DaemonFailure, DaemonLifetime, DaemonStopper, RunningDaemon,
};
#[cfg(feature = "latency-bench")]
pub use hosted::{HostedCapture, HostedPress};
pub use inference::admin::{remote_invite, remote_revoke};
pub use inference::client::RemoteClientError;
pub use inference::host::{InferenceHostError, serve_inference};
pub use inference::pairing::{Forgotten, PairingFailure, pair_server, read_invitation};
pub use log::{DaemonLogError, open_log_writer, read_log_tail};
pub(crate) use microphone::CurrentMicrophone;
pub(crate) use phone::{PhoneCommand, PhoneRecordingId, PhoneRequest};
pub use session::{
    Clarify, DaemonSession, ReplyError, RouteError, Routing, StartupError,
    SystemTranscriptionCommandError, SystemTranscriptionFollow, SystemTranscriptionSnapshot,
    SystemTranscriptionStarted, SystemTranscriptionStopped, TakenAsk, WakeWordStatus,
    WakeWordStatusError, restart_required_keys,
};
#[cfg(target_os = "macos")]
pub use shell::{LoginShellError, login_shell_path, needs_login_shell_path};
pub use shutdown::ShutdownError;
pub use storage::load_storage_key;
pub(crate) use system_transcription::{OwedNote, RecordingNotice, SessionEvent, UnsavedListing};

pub use inference::Paths as InferencePaths;
#[cfg(any(test, feature = "test-util"))]
pub use inference::pair_server_for_tests;
pub use inference::pairing::forget as forget_paired_server;
pub use inference::{PairedServer, paired_server};
/// What `aria doctor` needs to report about the relay without owning one.
pub use relay::SERVICE_TYPE as RELAY_SERVICE_TYPE;

pub use crate::ipc::{ClientError, ConnectError, DaemonEvent, EventStream, TransportFailure};
pub use aria_assistant::chat::{
    Ambiguous, AskCall, AssistantKind, AssistantReadiness, BrowserOpener, ChatChoice, ChatGuide,
    ChatReply, ChatRequest, ChatRequestError, ChatStage, ChatStageKind, CheckedAssistant,
    CommandLineApp, DiscoverError, Focus, Instructions, Project, ProjectsError, PromptCall,
    PromptChoice, PromptInput, SignInMethod, SignInProgress, Step, Ticket,
};
pub use aria_platform::delivery::OutputMode;
pub use aria_settings::DeliveryMode;
pub use aria_settings::config::AssistantId;
pub use aria_voice::dictation::{
    DictationOutcome, DictationRequest, DictationResult, DictationRoute, DictationStage,
    RecordingId, StopMode,
};
pub use aria_voice::enrollment::{
    EnrolledSpeaker, EnrollmentRequest, EnrollmentResult, EnrollmentStage,
};
pub use aria_voice::speaker::{Role, SpeakerName, SpeakerNameError};
pub use aria_voice::speech::{SpeechOutcome, SpeechRequest, SpeechStage};
pub use aria_voice::system_transcription::sessions::AudioSaving;
pub use aria_voice::system_transcription::{
    AUTO_STOP, Answer, Ended, FlowSnapshot, MicrophoneState, ParagraphJoin, Question, QuestionKind,
    SpeakerModel, StopReason, SystemTranscriptionStage, TextOnly, TranscriptLine, TranscriptSaving,
};
