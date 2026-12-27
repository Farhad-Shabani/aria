//! The daemon's shared wire contract: generated messages, wire-domain
//! conversions, and the bundled client.

mod client;
pub(crate) mod protocol;
#[allow(
    unreachable_pub,
    reason = "Prost and tonic generate public types and service modules"
)]
pub mod wire;

/// The health-reporter name a daemon serves its wake-word status under. Not a
/// gRPC service, so it never appears in reflection — only in health checks.
pub const WAKE_WORD_HEALTH_SERVICE: &str = "aria.wake_word";

/// The health-reporter name for the global dictation hotkey, by the same
/// rule: health checks only, never reflection.
pub const HOTKEY_HEALTH_SERVICE: &str = "aria.hotkey";

/// The health-reporter name for dictation's speech model, by the same rule:
/// unknown until the model loads, serving once it has, and not serving after
/// a load fails or the engine can't be set up. A press is then refused, and
/// the model loads again. Only a persistent daemon reports it.
pub const DICTATION_HEALTH_SERVICE: &str = "aria.dictation";

/// The health-reporter name for dictation history storage, by the same rule:
/// serving while the history database is usable, not serving after an open or
/// storage failure.
pub const HISTORY_HEALTH_SERVICE: &str = "aria.history";

pub use client::{ClientError, ConnectError, DaemonEvent, EventStream};
pub use client::{DaemonClient, Liveness, ProbeError, SpeechModelStatus, probe_daemon};
pub use protocol::TransportFailure;
