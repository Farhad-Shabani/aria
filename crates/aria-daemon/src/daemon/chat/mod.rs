//! Daemon ownership of chat: the runtime and the supervised actor that
//! schedules it.

mod actor;
mod control;
mod error;
mod records;
mod runtime;

pub(in crate::daemon) use actor::{ChatActor, ChatCallError, ChatHandle, channel};
pub(in crate::daemon) use control::{JobControl, JobEnd};
pub(in crate::daemon) use error::ChatError;
pub(in crate::daemon) use records::{ChatRecords, OutdatedError};
#[cfg(test)]
pub(in crate::daemon) use runtime::ChatJob;
#[cfg(test)]
pub(in crate::daemon) use runtime::tests::{
    AssistantOverrides, FailingAssistant, Log, logging_assistants, runtime_with,
};
pub(in crate::daemon) use runtime::{ChatRuntime, PromptJob};
