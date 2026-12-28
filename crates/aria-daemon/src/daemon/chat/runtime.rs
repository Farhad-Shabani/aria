//! One ask, start to finish: the assistant named by the request, the
//! chat it continues, and the reply's optional delivery. The actor
//! orders asks.

use super::super::config::{load_chat, load_memory};
use super::super::context::Context;
use super::super::history::HistoryStore;
use super::super::records::Records;
use super::super::stats::StatsRecorder;
use super::super::storage::StorageKey;
use super::super::subscriptions::Subscriptions;
use super::super::system_transcription::{NoteRun, SessionEvent, SessionEventEmitter};
use super::control::{JobControl, JobEnd};
use super::error::{ChatError, ResolveError};
use super::records::{About, ChatRecords, Reservation};
use aria_assistant::chat::ChatConfig;
use aria_assistant::chat::{
    AnswerShape, Ask, AskCall, Assistant, AssistantError, AssistantModel, AssistantStatus,
    ChatChoice, ChatEventEmitter, ChatGuide, ChatReply, ChatRequest, ChatStage, ChatStageKind,
    ChatSubscribers, ChatTarget, CliAssistant, CliConfig, DeliverCall, LocalAssistant, ModelGroup,
    ModelSource, Projects, PromptAnswer, PromptCall, PromptChoice, PromptInput, PromptInstructions,
    PromptRequest, PromptRun, Quoted, Recalled, RecordError, RenameError, Session, SessionHistory,
    SessionKey, SessionSpec, SignInError, SignInMethod, SignInProgress, Skill, Step, StepSink,
    Ticket, quoted, read_instructions, validate_offer,
};
use aria_assistant::memory::MemoryConfig;
use aria_assistant::memory::{DB_FILE, Store, load_profile_block};
use aria_assistant::prompts::{self, PromptContents, PromptDraft, PromptSource, SaveError};
use aria_kit::cancel::CancelToken;
use aria_platform::delivery::{
    DeliveryError, DeliveryFactory, DeliveryOutcome, OutputMode, PlatformTextDelivery,
    TargetPolicy, TextDelivery,
};
use aria_platform::volume::{self, Mounts};
use aria_primitives::error_chain;
use aria_primitives::private_fs::{PrivateDirectoryError, prepare_directory};
use aria_provider::ProviderError;
use aria_settings::config::AssistantId;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{
    ApplicationId, ChatKey, ChatName, LocalProvider, Prompt, PromptId, PromptKind, Prompts, Quote,
    SettingsCache, SettingsStore,
};
use aria_voice::config::SpeakerConfig;
use aria_voice::history::{
    AskSlot, HistoryContent, HistoryEntry, HistoryError, NewAsk, TextMark, Title,
};
use aria_voice::speaker::{ProfileStore, Role};
use aria_voice::stats::Usage;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

/// The first line names the result.
const BUILT_IN_NOTE: &str = include_str!("built_in_note.md");

/// How much of an assistant session the local model rereads with each ask.
const RECALL_BYTES: usize = 32 * 1024;

pub(in crate::daemon) enum ChatJob {
    Ask(AskJob),
    Prompt(PromptJob),
}

/// Binds `provider` at admission so later setting changes don't redirect it.
#[derive(Debug)]
pub(in crate::daemon) struct PromptJob {
    pub(in crate::daemon) request: PromptRequest,
    /// The history entry the text came from, which keeps the reply.
    made_from: Option<TextMark>,
    provider: Option<LocalProvider>,
    pub(in crate::daemon) note: Option<NoteRun>,
}

impl ChatJob {
    pub(in crate::daemon) fn assistant_id(&self) -> AssistantId {
        match self {
            Self::Ask(job) => job.assistant_id,
            Self::Prompt(job) => job.request.assistant_id,
        }
    }

    pub(in crate::daemon) fn tap_cancels(&self) -> bool {
        match self {
            Self::Ask(job) => job.tap_cancels,
            Self::Prompt(job) => job.request.tap_cancels,
        }
    }

    /// Only a prompt run: an ask's reply shows in the palette, which keeps
    /// Escape for itself.
    pub(in crate::daemon) fn escape_cancels(&self) -> bool {
        match self {
            Self::Ask(_) => false,
            Self::Prompt(job) => job.request.escape_cancels,
        }
    }

    pub(in crate::daemon) fn end(&self) -> JobEnd {
        match self {
            Self::Prompt(PromptJob {
                note: Some(note), ..
            }) => note.end(),
            Self::Ask(_) | Self::Prompt(_) => JobEnd::default(),
        }
    }

    fn provider(&self) -> Option<&LocalProvider> {
        match self {
            Self::Ask(job) => job.provider.as_ref(),
            Self::Prompt(job) => job.provider.as_ref(),
        }
    }
}

/// An ask queued on its chat's lane, with its model, server, and chat bound.
/// A named chat's folder is read on its turn so an earlier delete is seen.
#[derive(Debug)]
pub(in crate::daemon) struct AskJob {
    slot: Option<AskSlot>,
    started: Option<Box<StartedChat>>,
    text: String,
    guide: Option<Guide>,
    place: Place,
    pub(super) assistant_id: AssistantId,
    model_id: Option<String>,
    provider: Option<LocalProvider>,
    new_session: bool,
    output_mode: Option<OutputMode>,
    own_voice: bool,
    pub(super) tap_cancels: bool,
}

/// A chat whose name no client has yet. It leaves its records if the ask is
/// dropped before it is taken, as when the client goes away.
struct StartedChat {
    records: Arc<ChatRecords>,
    chat: Reservation,
    is_taken: bool,
}

impl Drop for StartedChat {
    fn drop(&mut self) {
        if self.is_taken {
            return;
        }
        let (records, chat) = (Arc::clone(&self.records), self.chat.clone());
        let forget = move || {
            if let Err(error) = records.forget(&chat) {
                tracing::warn!(error = %error_chain(&error), "a chat nobody has left its name behind");
            }
        };
        // A dropped request ends on the async runtime, which must not wait for
        // the disk.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(forget)),
            Err(_) => forget(),
        }
    }
}

impl std::fmt::Debug for StartedChat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StartedChat")
            .field("chat", &self.chat)
            .field("is_taken", &self.is_taken)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum Guide {
    Prompt(String),
    Skill(Skill),
}

struct TurnInput<'a> {
    text: Cow<'a, str>,
    skill: Option<Skill>,
}

/// Where an ask runs, as far as it's known before the ask's turn.
#[derive(Debug)]
enum Place {
    /// Known at once: a folder's own chat, or, with a name, one this
    /// ask started and recorded.
    Folder {
        workdir: PathBuf,
        chat: Option<Reservation>,
    },
    /// The folder the chat's record holds. `workdir` seeds one with
    /// no record.
    Named {
        chat: Reservation,
        workdir: Option<PathBuf>,
    },
}

impl AskJob {
    pub(super) fn admit(&mut self, runtime: &ChatRuntime) {
        self.slot = runtime.history.reserve_ask();
        if let Some(started) = &mut self.started {
            started.is_taken = true;
        }
    }

    pub(super) fn seed(&self) -> Option<&Path> {
        match &self.place {
            Place::Named { workdir, .. } => workdir.as_deref(),
            Place::Folder { .. } => None,
        }
    }

    pub(in crate::daemon) fn text(&self) -> &str {
        &self.text
    }

    /// Keys both the ask's lane and the session its run continues.
    pub(in crate::daemon) fn key(&self) -> SessionKey {
        match &self.place {
            Place::Folder {
                workdir,
                chat: None,
            } => SessionKey::folder(self.assistant_id, workdir),
            Place::Folder {
                chat: Some(chat), ..
            }
            | Place::Named { chat, .. } => SessionKey::named(chat),
        }
    }

    fn reservation(&self) -> Option<&Reservation> {
        match &self.place {
            Place::Folder { chat, .. } => chat.as_ref(),
            Place::Named { chat, .. } => Some(chat),
        }
    }

    /// The named chat the ask continues, or `None` for a folder's own chat.
    pub(in crate::daemon) fn chat(&self) -> Option<ChatKey> {
        self.reservation().map(|chat| (**chat).clone())
    }
}

#[derive(Clone, Copy, Default)]
struct EnabledRecords<'a> {
    history: Option<&'a HistoryStore>,
    stats: Option<&'a StatsRecorder>,
}

pub(in crate::daemon) struct ChatRuntime {
    home: PathBuf,
    cli_config: CliConfig,
    /// Read per chat, so a reply never types into an app with Aria off.
    settings: Arc<SettingsStore>,
    /// Read per chat, so an edit applies to the next chat.
    cache: Arc<SettingsCache>,
    /// Where chats and prompt results are saved, while history is on.
    history: Arc<HistoryStore>,
    stats: StatsRecorder,
    /// Without it, no turn is remembered.
    key: Arc<StorageKey>,
    delivery: DeliveryFactory,
    emitter: ChatEventEmitter,
    /// Tells that a chat about a transcript changed.
    session_events: SessionEventEmitter,
    /// Nudges the memory backlog after a turn worth remembering. `None`
    /// in a daemon that runs no backlog.
    memory_wake: Option<mpsc::Sender<()>>,
    records: Arc<ChatRecords>,
    typing: TypingTurns,
    #[cfg(test)]
    pub(in crate::daemon) assistant_overrides: Option<tests::AssistantOverrides>,
}

impl ChatRuntime {
    /// Resolves the assistant's settings per chat.
    #[allow(
        clippy::too_many_arguments,
        reason = "each is a service the daemon shares"
    )]
    pub(in crate::daemon) fn new(
        context: &Context<'_>,
        subscriptions: Arc<Subscriptions>,
        settings: Arc<SettingsStore>,
        cache: Arc<SettingsCache>,
        Records { history, stats }: Records,
        key: Arc<StorageKey>,
        records: Arc<ChatRecords>,
        session_events: SessionEventEmitter,
    ) -> Self {
        Self {
            home: context.home.clone(),
            cli_config: context.cli_config.clone(),
            settings,
            cache,
            history,
            stats,
            key,
            delivery: context.delivery.clone(),
            session_events,
            emitter: event_emitter(context, subscriptions),
            memory_wake: None,
            records,
            typing: TypingTurns::default(),
            #[cfg(test)]
            assistant_overrides: None,
        }
    }

    pub(in crate::daemon) fn waking_memory(self, wake: mpsc::Sender<()>) -> Self {
        Self {
            memory_wake: Some(wake),
            ..self
        }
    }

    pub(in crate::daemon) fn models(
        &self,
        assistant_id: AssistantId,
        cancel: &CancelToken,
    ) -> Result<Vec<AssistantModel>, AssistantError> {
        #[cfg(test)]
        if let Some(overrides) = &self.assistant_overrides {
            return (overrides.models)(assistant_id, cancel);
        }
        match self.cli(assistant_id) {
            Some(cli) => cli.models(cancel),
            None => self.local().models(cancel),
        }
    }

    fn cli(&self, id: AssistantId) -> Option<CliAssistant> {
        CliAssistant::for_id(id, &self.home, &self.cli_config)
    }

    pub(in crate::daemon) fn chat_skills(
        &self,
        cancel: &CancelToken,
    ) -> Result<(AssistantId, Vec<String>), ResolveError> {
        if cancel.is_cancelled() {
            return Err(ResolveError::Cancelled);
        }
        let settings = self.cache.effective();
        let assistant_id = aria_settings::Settings::from_file(&settings)
            .map_err(ResolveError::Settings)?
            .resolve_assistant_id();
        let Some(cli) = self.cli(assistant_id) else {
            return Ok((assistant_id, Vec::new()));
        };
        let names = cli.skill_names(
            || {
                let mounts = Mounts::load()
                    .map_err(|error| ResolveError::Directory(std::io::Error::other(error)))?;
                self.skills_workdir(&load_chat(&settings), &mounts, cancel)
            },
            cancel,
        )?;
        if cancel.is_cancelled() {
            return Err(ResolveError::Cancelled);
        }
        Ok((assistant_id, names))
    }

    /// Like the folder a new chat takes, but refused unread on a network volume. A hung mount
    /// would block the listing past any cancel.
    fn skills_workdir(
        &self,
        config: &ChatConfig,
        mounts: &Mounts,
        cancel: &CancelToken,
    ) -> Result<PathBuf, ResolveError> {
        let focused = Projects::focused_path(&self.home, config, mounts, cancel)
            .map_err(ResolveError::Projects)?;
        let folder = focused
            .as_deref()
            .or(config.workdir.as_deref())
            .map(|path| mounts.canonicalize(path))
            .transpose()
            .map_err(|error| {
                ResolveError::Directory(match error {
                    volume::Error::Io(error) => error,
                    volume::Error::Network => std::io::Error::other(error),
                })
            })?;
        self.resolve_workdir(config, folder.as_deref())
    }

    pub(in crate::daemon) fn model_group(
        &self,
        assistant_id: AssistantId,
        cancel: &CancelToken,
    ) -> Result<ModelGroup, ChatError> {
        if assistant_id == AssistantId::LocalModel {
            #[cfg(test)]
            if let Some(overrides) = &self.assistant_overrides {
                return Ok((overrides.local_group)());
            }
            let settings = self
                .settings
                .snapshot()
                .map_err(ChatError::Settings)?
                .settings;
            return Ok(aria_assistant::chat::local_model_group(
                settings.provider_endpoint.as_ref(),
                settings.model_id(assistant_id),
                cancel,
            )?);
        }
        let status = self.check_ready(assistant_id, cancel);
        let sources = if matches!(status, AssistantStatus::Ready) && !cancel.is_cancelled() {
            vec![ModelSource {
                server: None,
                models: self
                    .models(assistant_id, cancel)
                    .map_err(|error| RpcErrorCode::from(&ChatError::Assistant(error))),
                saved_alias: None,
            }]
        } else {
            Vec::new()
        };
        if cancel.is_cancelled() {
            return Err(AssistantError::Cancelled.into());
        }
        Ok(ModelGroup {
            assistant_id,
            status,
            sources,
        })
    }

    /// Reads live settings with no history. Never call for an admitted job.
    fn local(&self) -> LocalAssistant<SavedHistory<'static>> {
        let settings = self
            .settings
            .snapshot()
            .ok()
            .map(|snapshot| snapshot.settings);
        let settings = settings.as_ref();
        LocalAssistant::new(
            settings.and_then(|settings| settings.provider_endpoint.as_ref()),
            settings
                .and_then(|settings| settings.model_id(AssistantId::LocalModel))
                .map(str::to_owned),
            SavedHistory { history: None },
        )
    }

    /// Use one snapshot so a chat reads and writes history under the same policy.
    fn enabled_records(&self) -> Result<EnabledRecords<'_>, ChatError> {
        let settings = self
            .settings
            .snapshot()
            .map_err(ChatError::Settings)?
            .settings;
        Ok(EnabledRecords {
            history: settings.history_enabled.then_some(self.history.as_ref()),
            stats: settings.is_stats_enabled().then_some(&self.stats),
        })
    }

    pub(in crate::daemon) fn assistants(
        &self,
        ids: impl Iterator<Item = AssistantId>,
        cancel: &CancelToken,
    ) -> Vec<(AssistantId, AssistantStatus)> {
        ids.map(|assistant_id| (assistant_id, self.check_ready(assistant_id, cancel)))
            .collect()
    }

    pub(in crate::daemon) fn check_ready(
        &self,
        assistant_id: AssistantId,
        cancel: &CancelToken,
    ) -> AssistantStatus {
        #[cfg(test)]
        if let Some(overrides) = &self.assistant_overrides {
            return (overrides.ready)(assistant_id, cancel);
        }
        match self.cli(assistant_id) {
            Some(cli) => cli.check_ready(cancel),
            None => self.local().check_ready(cancel),
        }
    }

    pub(in crate::daemon) fn sign_in(
        &self,
        assistant_id: AssistantId,
        method: SignInMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(SignInProgress),
    ) -> Result<AssistantStatus, SignInError> {
        let check = || {
            if cancel.is_cancelled() {
                return Err(SignInError::Cancelled);
            }
            let status = self.check_ready(assistant_id, cancel);
            if cancel.is_cancelled()
                || matches!(
                    status,
                    AssistantStatus::Unchecked(AssistantError::Cancelled)
                )
            {
                return Err(SignInError::Cancelled);
            }
            Ok(status)
        };
        match check()? {
            AssistantStatus::SignedOut { .. } => {}
            AssistantStatus::NotInstalled { binary } => {
                return Err(SignInError::Missing { binary });
            }
            status => return Ok(status),
        }
        // An offer that fails the assistant's checks is never sent. The
        // sign-in can't finish without it, so it ends.
        let refused = Arc::new(AtomicBool::new(false));
        let stop = CancelToken::from_fn({
            let refused = Arc::clone(&refused);
            let cancel = cancel.clone();
            move || refused.load(Ordering::Relaxed) || cancel.is_cancelled()
        });
        let mut pass_valid = |offer: SignInProgress| {
            if validate_offer(&offer, assistant_id) {
                progress(offer);
            } else {
                refused.store(true, Ordering::Relaxed);
            }
        };
        let signed_in = self.sign_in_cli(assistant_id, method, &stop, &mut pass_valid);
        if refused.load(Ordering::Relaxed) {
            tracing::warn!(
                assistant = assistant_id.name(),
                "a sign-in offer failed its checks and was not sent"
            );
            return Err(SignInError::Failed);
        }
        signed_in?;
        check()
    }

    fn sign_in_cli(
        &self,
        assistant_id: AssistantId,
        method: SignInMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(SignInProgress),
    ) -> Result<(), SignInError> {
        #[cfg(test)]
        if let Some(overrides) = &self.assistant_overrides {
            return (overrides.sign_in)(assistant_id, method, cancel, progress);
        }
        match self.cli(assistant_id) {
            Some(cli) => cli.sign_in(method, cancel, progress),
            None => self.local().sign_in(method, cancel, progress),
        }
    }

    /// Binds the model the call runs and names a chat it starts,
    /// recording that chat's folder: nobody else knows the name yet.
    pub(in crate::daemon) fn prepare_ask_with(
        &self,
        call: AskCall,
        cancel: &CancelToken,
    ) -> Result<AskJob, ChatError> {
        if cancel.is_cancelled() {
            return Err(AssistantError::Cancelled.into());
        }
        let AskCall {
            text,
            chat,
            assistant_id,
            model_id,
            output_mode,
            own_voice,
            tap_cancels,
        } = call;
        let settings = self
            .settings
            .snapshot()
            .map_err(ChatError::Settings)?
            .settings;
        let model_id = model_id.or_else(|| settings.model_id(assistant_id).map(str::to_owned));
        let provider = settings.provider_endpoint;
        let (place, new_session, guide) = match chat {
            ChatChoice::Folder {
                workdir,
                new_session,
            } => {
                require_directory(&workdir)?;
                (
                    Place::Folder {
                        workdir,
                        chat: None,
                    },
                    new_session,
                    None,
                )
            }
            ChatChoice::Named {
                name,
                workdir,
                new_session,
            } => {
                let chat = self.records.reserve(ChatKey { assistant_id, name });
                (Place::Named { chat, workdir }, new_session, None)
            }
            ChatChoice::Start { workdir, quote } => {
                require_directory(&workdir)?;
                let place = self.start_chat(
                    assistant_id,
                    workdir,
                    &text,
                    quote,
                    settings.history_enabled,
                )?;
                (place, false, None)
            }
            ChatChoice::Guided { workdir, guide } => {
                require_directory(&workdir)?;
                let guide =
                    self.prepare_guide(guide, &settings.prompts, assistant_id, &workdir, cancel)?;
                if cancel.is_cancelled() {
                    return Err(AssistantError::Cancelled.into());
                }
                let place =
                    self.start_chat(assistant_id, workdir, &text, None, settings.history_enabled)?;
                (place, false, Some(guide))
            }
        };
        let chat = match &place {
            Place::Folder { chat, .. } => chat.clone(),
            Place::Named { .. } => None,
        };
        let started = chat.map(|chat| {
            Box::new(StartedChat {
                records: Arc::clone(&self.records),
                chat,
                is_taken: false,
            })
        });
        Ok(AskJob {
            slot: None,
            started,
            text,
            guide,
            place,
            assistant_id,
            model_id,
            provider,
            new_session,
            output_mode,
            own_voice,
            tap_cancels,
        })
    }

    fn prepare_guide(
        &self,
        guide: ChatGuide,
        prompts: &Prompts,
        assistant_id: AssistantId,
        workdir: &Path,
        cancel: &CancelToken,
    ) -> Result<Guide, ChatError> {
        match guide {
            ChatGuide::Prompt(id) => {
                let prompt = prompts
                    .find(id.as_str())
                    .filter(|prompt| prompt.enabled())
                    .ok_or(ChatError::GuideUnavailable)?;
                let instructions = read_instructions(prompt.file())?;
                Ok(Guide::Prompt(format!(
                    "{}\n\n",
                    instructions.as_str().trim_end()
                )))
            }
            ChatGuide::Skill(name) => self
                .cli(assistant_id)
                .ok_or(ChatError::GuideUnavailable)?
                .skill(name, workdir, cancel)?
                .map(Guide::Skill)
                .ok_or(ChatError::GuideUnavailable),
        }
    }

    fn start_chat(
        &self,
        assistant_id: AssistantId,
        workdir: PathBuf,
        text: &str,
        quote: Option<Quoted>,
        history_enabled: bool,
    ) -> Result<Place, ChatError> {
        // Folder and resume records persist even when history is off.
        let named_after = if history_enabled {
            quote.as_ref().map_or(text, |quote| quote.text.as_str())
        } else {
            "Chat"
        }
        .to_owned();
        let about = match quote {
            Some(Quoted { text, entry }) => {
                let transcript = entry
                    .map(|entry| self.history.quoted_transcript(entry, &text))
                    .transpose()
                    .map_err(ChatError::History)?
                    .flatten();
                let read = fingerprint(&text);
                About {
                    transcript,
                    read: transcript
                        .and_then(|transcript| self.whole_text(transcript))
                        .is_some_and(|whole| fingerprint(&whole) == read)
                        .then_some(read),
                    quote: Some(text),
                }
            }
            None => About::default(),
        };
        let chat =
            self.records
                .start(assistant_id, &named_after, &workdir, about, |transcript| {
                    self.history.is_current(transcript)
                })?;
        Ok(Place::Folder {
            workdir,
            chat: Some(chat),
        })
    }

    /// The request an ask runs, once its turn in its chat's lane has come.
    fn resolve(&self, job: AskJob) -> Result<ChatRequest, ChatError> {
        let (workdir, chat) = match job.place {
            Place::Folder { workdir, chat } => (workdir, chat),
            Place::Named { chat, workdir } => {
                let workdir = self.folder(&chat, workdir)?;
                (workdir, Some(chat))
            }
        };
        Ok(ChatRequest {
            text: job.text,
            workdir,
            assistant_id: job.assistant_id,
            model_id: job.model_id,
            name: chat.map(|chat| chat.name.clone()),
            new_session: job.new_session,
            output_mode: job.output_mode,
            own_voice: job.own_voice,
            tap_cancels: job.tap_cancels,
        })
    }

    /// Where a named chat runs: its recorded folder. Only one with
    /// no record runs in `requested`, which then becomes its folder.
    fn folder(&self, chat: &ChatKey, requested: Option<PathBuf>) -> Result<PathBuf, ChatError> {
        let key = SessionKey::named(chat);
        if let Some(workdir) = self.records.folders.recall(&key)? {
            return Ok(workdir);
        }
        let about = self.about_chat(chat)?;
        if self.is_outdated(&about) {
            return Err(ChatError::History(HistoryError::Missing));
        }
        let requested = requested.ok_or(ChatError::UnknownChat)?;
        // Check existing folders later so a missing one won't cost the question.
        require_directory(&requested)?;
        Ok(self.records.start_in(key, &requested, &about)?)
    }

    /// Runs one job to its end. Everything a caller learns arrives as an
    /// event under `ticket`.
    pub(in crate::daemon) fn execute(&self, ticket: Ticket, job: ChatJob, control: &JobControl) {
        let assistant_id = job.assistant_id();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if let Some(overrides) = &self.assistant_overrides {
                (overrides.execute)(self, ticket, job, control);
                return;
            }
            match self.cli(job.assistant_id()) {
                Some(cli) => self.execute_with(|_| cli, ticket, job, control),
                None => {
                    let provider = job.provider().cloned();
                    self.execute_with(
                        |history| {
                            LocalAssistant::new(provider.as_ref(), None, SavedHistory { history })
                        },
                        ticket,
                        job,
                        control,
                    );
                }
            }
        }));
        if outcome.is_err() {
            tracing::error!(%ticket, "a chat job panicked");
            self.emitter.emit(ChatStage {
                ticket,
                assistant_id,
                kind: ChatStageKind::Failed {
                    code: RpcErrorCode::Internal,
                    message: "the operation ended unexpectedly".to_owned(),
                    history_entry_id: None,
                },
            });
        }
    }

    /// Builds the assistant from the history the run may recall from.
    fn execute_with<'a, A: Assistant>(
        &'a self,
        assistant: impl FnOnce(Option<&'a HistoryStore>) -> A,
        ticket: Ticket,
        job: ChatJob,
        control: &JobControl,
    ) {
        let assistant_id = job.assistant_id();
        if control.cancellation().is_cancelled() {
            let saved = match job {
                ChatJob::Ask(job) => self.save_unstarted(job, None),
                ChatJob::Prompt(job) => {
                    if let Some(note) = job.note {
                        note.cancelled(control);
                    }
                    None
                }
            };
            self.cancel_unstarted(ticket, assistant_id, saved);
            return;
        }
        // Read as the run starts rather than at admission, so turning history
        // off while the job waited keeps it out of history. A prompt run with
        // no entry saves nothing, so it doesn't read the settings.
        let may_be_kept = match &job {
            ChatJob::Ask(_) => true,
            ChatJob::Prompt(job) => job.made_from.is_some(),
        };
        let records = match may_be_kept.then(|| self.enabled_records()).transpose() {
            Ok(records) => records.unwrap_or_default(),
            Err(error) => return self.report(ticket, assistant_id, Err(error)),
        };
        let assistant = assistant(records.history);
        let mut steps = StepRelay::new(&self.emitter, ticket, assistant_id);
        steps.step(Step::Thinking);
        let outcome = match job {
            ChatJob::Ask(job) => self.ask(&assistant, &mut steps, job, records, control),
            ChatJob::Prompt(job) => {
                let outcome = self.run_prompt(&assistant, &job, records.history, control);
                if let Some(note) = job.note {
                    note.ended(outcome.is_ok(), control);
                }
                outcome
            }
        };
        self.report(ticket, assistant_id, outcome);
    }

    /// Emits how a job ended.
    fn report(
        &self,
        ticket: Ticket,
        assistant_id: AssistantId,
        outcome: Result<ChatStageKind, ChatError>,
    ) {
        let kind = match outcome {
            Ok(kind) => kind,
            Err(error) => failed(&error, None),
        };
        if let ChatStageKind::Failed { code, .. } = &kind {
            tracing::warn!(%ticket, assistant = assistant_id.name(), code = code.label(), "chat job failed");
        } else {
            tracing::info!(%ticket, assistant = assistant_id.name(), "chat job replied");
        }
        self.emitter.emit(ChatStage {
            ticket,
            assistant_id,
            kind,
        });
    }

    /// The contents of a prompt's file. For a stored prompt, that is the file the list names now.
    pub(in crate::daemon) fn prompt_contents(
        &self,
        source: PromptSource,
    ) -> Result<PromptContents, ChatError> {
        let file = match source {
            PromptSource::File(file) => file,
            PromptSource::Stored(id) => self
                .settings
                .snapshot()
                .map_err(ChatError::Settings)?
                .settings
                .prompts
                .find(id.as_str())
                .ok_or(ChatError::UnknownPrompt)?
                .file()
                .to_path_buf(),
        };
        Ok(prompts::contents(&file)?)
    }

    /// Saves through the daemon's own store, so the prompt reaches its cache,
    /// and each client that watches settings, at once.
    pub(in crate::daemon) fn save_prompt(&self, draft: PromptDraft) -> Result<Prompt, SaveError> {
        prompts::save(&self.home, &self.settings, draft)
    }

    pub(in crate::daemon) fn remove_prompt(&self, id: &PromptId) -> Result<Prompt, SaveError> {
        prompts::remove(&self.settings, id)
    }

    /// The prompt and assistant as stored now. A later edit applies to the next run. A one-off
    /// prompt needs no stored prompt.
    pub(in crate::daemon) fn prepare_prompt(
        &self,
        call: PromptCall,
    ) -> Result<PromptJob, ChatError> {
        let snapshot = self.settings.snapshot().map_err(ChatError::Settings)?;
        let one_off = |instructions| {
            (
                prompts::one_off_name(&instructions),
                PromptKind::Compose,
                PromptInstructions::OneOff(instructions),
            )
        };
        let (name, kind, instructions) = match call.prompt {
            PromptChoice::Stored(id) => {
                let prompt = snapshot
                    .settings
                    .prompts
                    .find(id.as_str())
                    .ok_or(ChatError::UnknownPrompt)?;
                if !prompt.enabled() {
                    return Err(ChatError::PromptOff);
                }
                (
                    prompt.name().to_owned(),
                    prompt.kind(),
                    PromptInstructions::File(prompt.file().to_path_buf()),
                )
            }
            PromptChoice::OneOff(instructions) => one_off(instructions),
            PromptChoice::BuiltInNote => {
                let note = aria_assistant::chat::Instructions::new(BUILT_IN_NOTE.to_owned())
                    .expect("the built-in prompt is valid");
                (
                    prompts::one_off_name(&note),
                    PromptKind::Compose,
                    PromptInstructions::Note(note),
                )
            }
        };
        let assistant_id = snapshot.settings.resolve_assistant_id();
        let (text, made_from) = match call.input {
            PromptInput::Text(text) => (text, None),
            PromptInput::Entry(id) => {
                let read = || {
                    let made_from = self.history.mark(id)?;
                    let text = self.history.get(id)?.prompt_text()?;
                    Ok((text, Some(made_from)))
                };
                read().map_err(ChatError::History)?
            }
        };
        let request = PromptRequest {
            text,
            name,
            kind,
            instructions,
            assistant_id,
            model_id: snapshot.settings.model_id(assistant_id).map(str::to_owned),
            application: call.application,
            tap_cancels: call.tap_cancels,
            escape_cancels: call.escape_cancels,
            output_mode: call.output_mode,
        };
        Ok(PromptJob {
            request,
            made_from,
            provider: snapshot.settings.provider_endpoint,
            note: None,
        })
    }

    /// Ends a chat that never ran, the way a cancelled run ends.
    pub(in crate::daemon) fn cancel_unstarted(
        &self,
        ticket: Ticket,
        assistant_id: AssistantId,
        history_entry_id: Option<u64>,
    ) {
        self.emitter.emit(ChatStage {
            ticket,
            assistant_id,
            kind: failed(&cancelled(), history_entry_id),
        });
    }

    pub(super) fn save_unstarted(&self, mut job: AskJob, seed: Option<PathBuf>) -> Option<u64> {
        let _asking = self.records.asking();
        let _reservation = job.reservation().cloned();
        let save = || -> Result<Option<u64>, ChatError> {
            let Some(history) = self.enabled_records()?.history else {
                return Ok(None);
            };
            // Only the running ask may establish a named chat's folder.
            if let Place::Named { chat, workdir } = job.place {
                let Some(workdir) = self
                    .records
                    .folders
                    .recall(&SessionKey::named(&chat))?
                    .or(seed)
                    .or(workdir)
                else {
                    return Ok(None);
                };
                job.place = Place::Folder {
                    workdir,
                    chat: Some(chat),
                };
            }
            let slot = job.slot.take();
            let request = self.resolve(job)?;
            let about = self.about(&request)?;
            let now = (SystemTime::now(), Instant::now());
            Ok(self.save(history, &request, slot, &about, Err(&cancelled()), now))
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(save))
            .unwrap_or_else(|_panic| {
                tracing::error!("saving a cancelled question panicked");
                Ok(None)
            })
            .unwrap_or_else(|error| {
                let code = RpcErrorCode::from(&error);
                tracing::warn!(
                    code = code.label(),
                    "a cancelled question could not be saved"
                );
                self.history.warn(format!(
                    "A cancelled question could not be saved: {}",
                    code.words()
                ));
                None
            })
    }

    /// Forgets the resume id and the folder before the asks go, so a delete
    /// that fails partway never leaves deleted context for the next ask to
    /// continue. Answers whether the daemon knew the chat.
    pub(in crate::daemon) fn delete_chat(&self, chat: &ChatKey) -> Result<bool, ChatError> {
        let about = self.records.about(chat)?;
        let had_folder = self.records.forget(chat)?;
        let had_asks = self
            .history
            .delete_chat(chat)
            .map_err(ChatError::DeleteChat)?;
        self.tell_changed(about);
        Ok(had_folder || had_asks)
    }

    /// Moves the chat's folder record, then its resume ID, then its saved
    /// asks to `name`. A step that fails puts the ones before it back, so the
    /// chat stays whole under one of its names.
    pub(in crate::daemon) fn rename_chat(
        &self,
        chat: &ChatKey,
        name: ChatName,
    ) -> Result<ChatKey, ChatError> {
        if name == chat.name {
            return match self.records.folders.recall(&SessionKey::named(chat))? {
                Some(_) => Ok(chat.clone()),
                None => Err(ChatError::UnknownChat),
            };
        }
        let renamed = ChatKey {
            assistant_id: chat.assistant_id,
            name,
        };
        let (old, new) = (SessionKey::named(chat), SessionKey::named(&renamed));
        let about = self.records.about(chat)?;
        // Held until the last record has the new name, so no look at the
        // outdated chats finds the records apart.
        let mut held = self.records.held();
        self.records
            .folders
            .rename(&old, new.clone())
            .map_err(|error| match error {
                RenameError::Taken => ChatError::NameTaken,
                RenameError::Unknown => ChatError::UnknownChat,
                RenameError::Record(error) => ChatError::Record(error),
            })?;
        let undo_folder = || {
            if let Err(error) = self.records.folders.rename(&new, old.clone()) {
                tracing::warn!(error = %error_chain(&error), "a chat's folder could not be renamed back");
            }
        };
        if let Err(error) = self.records.sessions.rename(&old, new.clone()) {
            undo_folder();
            return Err(error.into());
        }
        if let Err(error) = self.history.rename_chat(chat, &renamed.name) {
            if let Err(error) = self.records.sessions.rename(&new, old.clone()) {
                tracing::warn!(error = %error_chain(&error), "a chat's resume ID could not be renamed back");
            }
            undo_folder();
            return Err(match error {
                HistoryError::ChatNameTaken => ChatError::NameTaken,
                error => ChatError::RenameChat(error),
            });
        }
        match held.remove(&old) {
            Some(about) => held.insert(new, about),
            None => held.remove(&new),
        };
        self.tell_changed(about);
        Ok(renamed)
    }

    /// Tells who shows the transcript that its chats changed.
    fn tell_changed(&self, about: Option<About>) {
        let Some(transcript) = about.and_then(|about| about.transcript) else {
            return;
        };
        let path = self
            .history
            .read_store(|store| store.transcript_of(transcript.entry()));
        if let Ok(Some(path)) = path {
            self.session_events.emit(SessionEvent::changed(&path));
        }
    }

    /// Run this off the async runtime because project discovery reads from disk.
    pub(in crate::daemon) fn resolve_target(&self) -> Result<ChatTarget, ResolveError> {
        let settings = self.cache.effective();
        let assistant_id = aria_settings::Settings::from_file(&settings)
            .map_err(ResolveError::Settings)?
            .resolve_assistant_id();
        let config = load_chat(&settings);
        let projects = Projects::load_with(&self.home, &config).map_err(ResolveError::Projects)?;
        let focused = projects.focused().map(|project| project.path.as_path());
        Ok(ChatTarget {
            workdir: self.resolve_workdir(&config, focused)?,
            assistant_id,
        })
    }

    fn resolve_workdir(
        &self,
        config: &ChatConfig,
        focused: Option<&Path>,
    ) -> Result<PathBuf, ResolveError> {
        match focused.or(config.workdir.as_deref()) {
            Some(path) => resolve_directory(path).map_err(ResolveError::Directory),
            None => general_directory(&self.home).map_err(ResolveError::GeneralDirectory),
        }
    }

    fn chat_config(&self) -> ChatConfig {
        load_chat(&self.cache.effective())
    }

    fn ask<A: Assistant>(
        &self,
        assistant: &A,
        steps: &mut StepRelay<'_>,
        mut job: AskJob,
        EnabledRecords { history, stats }: EnabledRecords<'_>,
        control: &JobControl,
    ) -> Result<ChatStageKind, ChatError> {
        let guide = job.guide.take();
        let _asking = self.records.asking();
        let _reservation = job.reservation().cloned();
        let slot = job.slot.take();
        let request = self.resolve(job)?;
        let mut about = self.about(&request)?;
        // Listed before the check, so a deletion after it ends the run.
        let run = self.records.run(request.chat().as_ref(), about.transcript);
        if self.is_outdated(&about) {
            // Its transcript went after the ask found a folder for it.
            if let (Some(chat), Some(transcript)) = (request.chat(), about.transcript) {
                self.records.forget_late(&chat, transcript)?;
            }
            return Err(ChatError::History(HistoryError::Missing));
        }
        let has_new_text = self.follow_text(&mut about);
        let started = (SystemTime::now(), Instant::now());
        let outcome = self.answer(
            assistant,
            steps,
            &request,
            guide,
            (&about, has_new_text, history),
            (control, &run.cancellation(control.cancellation())),
        );
        let outcome = match outcome {
            Err(_) if self.is_outdated(&about) => Err(ChatError::History(HistoryError::Missing)),
            outcome => outcome,
        };
        let history_entry_id = history.and_then(|history| {
            self.save(history, &request, slot, &about, outcome.as_ref(), started)
        });
        if let (Some(stats), Ok(answer)) = (stats, &outcome)
            && !answer.text.trim().is_empty()
        {
            stats.record(Usage::ask());
        }
        Ok(match outcome {
            Ok(answer) => replied(answer.text, answer.delivered, history_entry_id),
            Err(error) => failed(&error, history_entry_id),
        })
    }

    /// The transcript's text as it is now, or `None` when it can't be read or
    /// quoted whole.
    fn whole_text(&self, transcript: TextMark) -> Option<Quote> {
        let entry = self.history.get(transcript.entry()).ok()?;
        Quote::new(entry.prompt_text().ok()?).ok()
    }

    /// Makes the quote of a chat about a whole transcript its text as it is
    /// now. Answers whether the assistant hasn't read that text yet: a final
    /// pass or a speaker's name can change it.
    fn follow_text(&self, about: &mut About) -> bool {
        let (Some(transcript), Some(read)) = (about.transcript, &about.read) else {
            return false;
        };
        let Some(text) = self.whole_text(transcript) else {
            return false;
        };
        let now = fingerprint(&text);
        let is_new = now != *read;
        about.quote = Some(text);
        about.read = Some(now);
        is_new
    }

    /// Whether the transcript the chat is about was deleted or lost words since
    /// the chat began.
    fn is_outdated(&self, about: &About) -> bool {
        about
            .transcript
            .is_some_and(|mark| self.history.is_current(mark).is_ok_and(|is| !is))
    }

    fn save(
        &self,
        history: &HistoryStore,
        request: &ChatRequest,
        slot: Option<AskSlot>,
        about: &About,
        outcome: Result<&Answer, &ChatError>,
        started: (SystemTime, Instant),
    ) -> Option<u64> {
        let (reply, resume, failure) = match outcome {
            Ok(answer) => (
                Some(answer.text.as_str()),
                answer.resume.as_deref(),
                answer
                    .delivered
                    .and_then(Result::err)
                    .map(|code| RpcFailure::new(code, "the reply couldn't be typed")),
            ),
            Err(error) => {
                let code = RpcErrorCode::from(error);
                // The error's own text can quote the provider.
                (None, None, Some(RpcFailure::new(code, code.words())))
            }
        };
        let (created_at_ms, duration_ms) = elapsed_ms(started);
        let saved = history.save_ask(NewAsk {
            slot,
            request: &request.text,
            quote: about.quote.as_ref(),
            transcript: about.transcript,
            reply,
            workdir: &request.workdir,
            resume,
            chat: request.chat(),
            created_at_ms,
            duration_ms,
            failure,
        });
        let saved = saved.ok()?;
        if let Some(chat) = request.chat()
            && let Err(error) = self.records.folders.mark_saved(&SessionKey::named(&chat))
        {
            tracing::warn!(error = %error_chain(&error), "a chat's name may outlive its asks");
        }
        Some(saved)
    }

    fn about(&self, request: &ChatRequest) -> Result<About, RecordError> {
        match request.chat() {
            Some(chat) => self.about_chat(&chat),
            None => Ok(About::default()),
        }
    }

    /// What `chat` is about. History knows it even while it is turned off, and
    /// for a chat whose record was lost.
    fn about_chat(&self, chat: &ChatKey) -> Result<About, RecordError> {
        Ok(self.records.about(chat)?.unwrap_or_else(|| About {
            transcript: self.history.chat_transcript(chat),
            ..About::default()
        }))
    }

    fn answer<A: Assistant>(
        &self,
        assistant: &A,
        steps: &mut StepRelay<'_>,
        request: &ChatRequest,
        guide: Option<Guide>,
        (about, has_new_text, history): (&About, bool, Option<&HistoryStore>),
        (control, cancel): (&JobControl, &CancelToken),
    ) -> Result<Answer, ChatError> {
        let config = self.chat_config();
        require_directory(&request.workdir)?;
        // The target is bound before the assistant runs, so a refusal costs
        // nothing and a window switch during the run is caught at delivery.
        let (delivery, refused) = match request.output_mode {
            None => (None, None),
            Some(mode) => {
                match Delivery::prepare(
                    mode,
                    self.target_policy(None)?,
                    config.delivery_timeout,
                    &self.delivery,
                    cancel,
                ) {
                    Ok(delivery) => (Some(delivery), None),
                    // The reply still reaches the caller, just not typed there.
                    Err(ChatError::Delivery(DeliveryError::ApplicationExcluded)) => {
                        (None, Some(RpcErrorCode::ApplicationExcluded))
                    }
                    Err(error) => return Err(error),
                }
            }
        };

        let memory = self.memory();
        let profile = memory
            .as_ref()
            .and_then(|memory| load_profile_block(&memory.dir));
        let input = match guide {
            Some(Guide::Skill(skill)) => TurnInput {
                text: Cow::Borrowed(&request.text),
                skill: Some(skill.with_profile(profile)),
            },
            Some(Guide::Prompt(mut prefix)) => {
                if let Some(block) = profile {
                    prefix.push_str(&block);
                    prefix.push_str("\n\n");
                }
                prefix.push_str(&request.text);
                TurnInput {
                    text: Cow::Owned(prefix),
                    skill: None,
                }
            }
            None => {
                let quote = self.ask_quote(request, about, has_new_text, history)?;
                let question = quoted(quote.as_deref(), &request.text);
                TurnInput {
                    text: Cow::Owned(match profile {
                        Some(block) => format!("{block}\n\n{question}"),
                        None => question,
                    }),
                    skill: None,
                }
            }
        };
        let Reply { text, resume } =
            self.turn(assistant, steps, request, input, config.timeout, cancel)?;
        if let Some(resume) = &resume {
            self.records
                .go_on(request.key(), resume, about, || self.is_outdated(about))?;
        }
        if let Some(memory) = &memory
            && request.own_voice
        {
            self.remember(memory, request);
        }

        let delivered = match (refused, delivery) {
            (Some(code), _) => Some(Err(code)),
            (None, Some(delivery)) => Some(delivery.deliver(&text, &self.typing, control)),
            (None, None) => None,
        };
        Ok(Answer {
            text,
            resume,
            delivered,
        })
    }

    /// No memory, chat, or project: the transcript and the user's
    /// instructions are all the assistant sees. The target is bound before the
    /// assistant runs, so speech meant for an app with Aria off, or for an app
    /// the user has since left, is never sent.
    fn run_prompt<A: Assistant>(
        &self,
        assistant: &A,
        job: &PromptJob,
        history: Option<&HistoryStore>,
        control: &JobControl,
    ) -> Result<ChatStageKind, ChatError> {
        let request = &job.request;
        // Listed before the check, so a deletion after it ends the run.
        let run = job
            .made_from
            .map(|made_from| self.records.run(None, Some(made_from)));
        let cancel = control.cancellation();
        let cancel = &run
            .as_ref()
            .map_or_else(|| cancel.clone(), |run| run.cancellation(cancel));
        let config = self.chat_config();
        let started = (SystemTime::now(), Instant::now());
        // Prepared before the run, so a front app that refuses typing fails
        // it before the assistant spends any time.
        let delivery = request
            .output_mode
            .map(|mode| {
                Delivery::prepare(
                    mode,
                    self.target_policy(request.application.as_ref())?,
                    config.delivery_timeout,
                    &self.delivery,
                    cancel,
                )
            })
            .transpose()?;
        if history.is_none() && job.note.as_ref().is_some_and(NoteRun::needs_history) {
            return Err(ChatError::PromptOff);
        }
        self.check_text(job.made_from)?;
        let answer = self.prompt_answer(assistant, request, config.timeout, cancel);
        let PromptAnswer { text, title } = match answer {
            Ok(answer) if !cancel.is_cancelled() => answer,
            answer => {
                self.check_text(job.made_from)?;
                return Err(answer.err().unwrap_or_else(cancelled));
            }
        };
        if job.note.is_some() && !control.commit() {
            return Err(cancelled());
        }
        let delivered = delivery.map(|delivery| delivery.deliver(&text, &self.typing, control));
        let is_blank = text.trim().is_empty();
        if let (Some(history), Some(made_from)) = (history, job.made_from)
            && (job.note.is_some() || !is_blank)
        {
            let (created_at_ms, _) = elapsed_ms(started);
            let kept = if is_blank { "" } else { &text };
            if let Some(note) = &job.note {
                note.saving();
            }
            let title = title
                .filter(|_| job.note.is_some())
                .and_then(|title| Title::new(&title).ok());
            let title = title.as_ref();
            let saved = history.save_result(made_from, &request.name, kept, title, created_at_ms);
            if let (Some(note), Ok(true)) = (&job.note, &saved) {
                note.titled();
            }
            // The reply reaches whoever asked for it. A note exists nowhere
            // but in history.
            if job.note.is_some() {
                saved.map_err(|error| match self.check_text(job.made_from) {
                    Err(gone) => gone,
                    Ok(()) => ChatError::History(error),
                })?;
            }
        }
        Ok(replied(text, delivered, None))
    }

    /// Fails once the text a run read went, or lost words.
    fn check_text(&self, made_from: Option<TextMark>) -> Result<(), ChatError> {
        let Some(made_from) = made_from else {
            return Ok(());
        };
        let is_current = |mark| self.history.is_current(mark).map_err(ChatError::History);
        if is_current(made_from)? {
            return Ok(());
        }
        let now = self.history.mark(made_from.entry());
        Err(match is_current(now.map_err(ChatError::History)?)? {
            true => ChatError::WordsChanged,
            false => ChatError::History(HistoryError::Missing),
        })
    }

    pub(in crate::daemon) fn deliver(
        &self,
        call: &DeliverCall,
        control: &JobControl,
    ) -> Result<DeliveryOutcome, ChatError> {
        #[cfg(test)]
        if let Some(deliver) = self
            .assistant_overrides
            .as_ref()
            .and_then(|overrides| overrides.deliver.as_ref())
        {
            return deliver(call, control);
        }
        let cancel = control.cancellation();
        if cancel.is_cancelled() {
            return Err(ChatError::Delivery(DeliveryError::Cancelled));
        }
        let config = self.chat_config();
        Delivery::prepare(
            call.output_mode,
            self.target_policy(call.application.as_ref())?,
            config.delivery_timeout,
            &self.delivery,
            cancel,
        )?
        .send(&call.text, &self.typing, control)
        .map_err(ChatError::Delivery)
    }

    fn prompt_answer<A: Assistant>(
        &self,
        assistant: &A,
        request: &PromptRequest,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<PromptAnswer, ChatError> {
        let (instructions, shape) = match &request.instructions {
            PromptInstructions::File(path) => (read_instructions(path)?, AnswerShape::Text),
            PromptInstructions::OneOff(text) => (text.clone(), AnswerShape::Text),
            PromptInstructions::Note(text) => (text.clone(), AnswerShape::TitledText),
        };
        let run = PromptRun {
            model_id: request.model_id.as_deref(),
            kind: request.kind,
            instructions: instructions.as_str(),
            transcript: &request.text,
            shape,
        };
        assistant
            .run_prompt(&run, cancel, timeout)
            .map_err(|error| {
                ChatError::Assistant(diagnose(assistant, request.assistant_id, error, cancel).error)
            })
    }

    /// Refuses an app with Aria off and, when given, any app but `application`.
    fn target_policy(
        &self,
        application: Option<&ApplicationId>,
    ) -> Result<TargetPolicy, ChatError> {
        let overrides = self
            .settings
            .snapshot()
            .map_err(ChatError::Settings)?
            .settings
            .application_overrides;
        Ok(TargetPolicy {
            overridden_for: application.map(|id| id.as_str().to_owned()),
            excluded: overrides.excluded_ids(),
        })
    }

    /// One turn on the request's chat: continues or restarts it, and prompts the
    /// assistant.
    fn turn<A: Assistant>(
        &self,
        assistant: &A,
        steps: &mut StepRelay<'_>,
        request: &ChatRequest,
        input: TurnInput<'_>,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<Reply, ChatError> {
        let key = request.key();
        // Forgetting happens before the chat, so a failed one cannot
        // resurrect the session the user asked to drop.
        let resume = if request.new_session {
            self.records.sessions.forget(&key)?;
            None
        } else {
            self.records.sessions.recall(&key)?
        };

        let mut session = assistant.open(SessionSpec {
            workdir: &request.workdir,
            model_id: request.model_id.as_deref(),
            resume: resume.as_deref(),
            skill: input.skill,
        });
        let text = match session.prompt(&input.text, steps, cancel, timeout) {
            Ok(text) => text,
            Err(error) => {
                let diagnosis = diagnose(assistant, request.assistant_id, error, cancel);
                if resume.is_some() && diagnosis.forget_session {
                    self.records.sessions.forget(&key)?;
                }
                return Err(diagnosis.error.into());
            }
        };
        let resume = session.resume_id().map(str::to_owned);
        Ok(Reply { text, resume })
    }

    /// What an ask quotes: a text that is new to the assistant, or in a new
    /// assistant session what the chat is about. A resumed one has read it.
    fn ask_quote<'a>(
        &self,
        request: &ChatRequest,
        about: &'a About,
        has_new_text: bool,
        history: Option<&HistoryStore>,
    ) -> Result<Option<Cow<'a, Quote>>, ChatError> {
        let Some(chat) = request.chat() else {
            return Ok(None);
        };
        if !has_new_text
            && !request.new_session
            && self.records.sessions.recall(&request.key())?.is_some()
        {
            return Ok(None);
        }
        match (&about.quote, history) {
            (Some(quote), _) => Ok(Some(Cow::Borrowed(quote))),
            (None, Some(history)) => Ok(history
                .chat_quote(&chat)
                .map_err(ChatError::History)?
                .map(Cow::Owned)),
            (None, None) => Ok(None),
        }
    }

    /// The memory section when it is on.
    fn memory(&self) -> Option<MemoryConfig> {
        let settings = self.cache.effective();
        let config = load_memory(&settings.memory, &self.home);
        config.enabled.then_some(config)
    }

    /// Keeps what the owner said, for extraction later. Only a recording
    /// the own-voice gate judged reaches here, and only an enrolled owner
    /// can be the one it judged for.
    fn remember(&self, memory: &MemoryConfig, request: &ChatRequest) {
        if !self.owner_enrolled() {
            tracing::warn!("no owner is enrolled; the chat is not remembered");
            return;
        }
        let at_rest = match self.key.load() {
            Ok(at_rest) => at_rest,
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "without the storage key, the chat is not remembered");
                return;
            }
        };
        let session = request.memory_session().to_string();
        let recorded = Store::open(&memory.dir.join(DB_FILE), &at_rest)
            .and_then(|store| store.add_turn(&session, &request.text));
        if let Err(error) = recorded {
            tracing::warn!(error = %error_chain(&error), "chat turn not remembered");
            return;
        }
        // A full slot means a nudge is already waiting; one is enough.
        if let Some(wake) = &self.memory_wake {
            let _ = wake.try_send(());
        }
    }

    fn owner_enrolled(&self) -> bool {
        let settings = self.cache.effective();
        let config = SpeakerConfig::load(&settings.speaker, &self.home);
        aria_voice::speaker::usable_profiles(ProfileStore::open(&config.profiles_dir).read_all())
            .iter()
            .any(|profile| profile.role == Role::Owner)
    }
}

/// What one prompt to an assistant answered, and the assistant session it went on.
struct Reply {
    text: String,
    resume: Option<String>,
}

/// Relays each change of step as a `Working` stage.
struct StepRelay<'a> {
    last: Option<Step>,
    emitter: &'a ChatEventEmitter,
    ticket: Ticket,
    assistant_id: AssistantId,
}

impl<'a> StepRelay<'a> {
    fn new(emitter: &'a ChatEventEmitter, ticket: Ticket, assistant_id: AssistantId) -> Self {
        Self {
            last: None,
            emitter,
            ticket,
            assistant_id,
        }
    }
}

impl StepSink for StepRelay<'_> {
    fn step(&mut self, step: Step) {
        if self.last.as_ref() == Some(&step) {
            return;
        }
        self.emitter.emit(ChatStage {
            ticket: self.ticket,
            assistant_id: self.assistant_id,
            kind: ChatStageKind::Working(step.clone()),
        });
        self.last = Some(step);
    }
}

struct Diagnosis {
    error: AssistantError,
    forget_session: bool,
}

/// A failed run may mean the CLI is signed out, and an HTTP error may mean
/// the model server lacks the model. The error text differs across versions
/// and servers, so the readiness check decides.
fn diagnose<A: Assistant>(
    assistant: &A,
    assistant_id: AssistantId,
    error: AssistantError,
    cancel: &CancelToken,
) -> Diagnosis {
    let status = matches!(
        error,
        AssistantError::Failed(_) | AssistantError::Provider(ProviderError::HttpStatus)
    )
    .then(|| assistant.check_ready(cancel));
    // A ready CLI may have deleted the session. An unchecked one may
    // simply be unable to read its credentials.
    let forget_session = matches!(error, AssistantError::Failed(_))
        && matches!(status, Some(AssistantStatus::Ready));
    let error = match status {
        Some(AssistantStatus::SignedOut { fix }) => AssistantError::SignedOut {
            assistant: assistant_id,
            fix,
        },
        Some(AssistantStatus::ModelMissing { model }) => AssistantError::ModelMissing { model },
        _ => error,
    };
    Diagnosis {
        error,
        forget_session,
    }
}

/// Recalls an assistant session's asks from the history store, or nothing
/// while history is off.
struct SavedHistory<'a> {
    history: Option<&'a HistoryStore>,
}

impl SessionHistory for SavedHistory<'_> {
    fn recall(&self, resume: &str) -> Recalled {
        let Some(history) = self.history else {
            return Recalled::default();
        };
        let recalled = history.session_quote(resume).and_then(|quote| {
            let entries = history.recall(resume, RECALL_BYTES)?;
            Ok(Recalled {
                quote,
                asks: entries.into_iter().filter_map(ask).collect(),
            })
        });
        recalled.unwrap_or_else(|error| {
            tracing::warn!(error = %error_chain(&error), "the assistant session could not be recalled");
            Recalled::default()
        })
    }
}

fn ask(entry: HistoryEntry) -> Option<Ask> {
    match entry.content {
        HistoryContent::Ask { reply, .. } => Some(Ask {
            request: entry.text,
            reply: reply?,
        }),
        HistoryContent::Dictation(_) | HistoryContent::SystemTranscription { .. } => None,
    }
}

fn cancelled() -> ChatError {
    ChatError::Assistant(AssistantError::Cancelled)
}

fn failed(error: &ChatError, history_entry_id: Option<u64>) -> ChatStageKind {
    ChatStageKind::Failed {
        code: error.into(),
        message: error_chain(error),
        history_entry_id,
    }
}

/// A reply's delivery, bound to its target before the assistant runs.
struct Delivery {
    policy: TargetPolicy,
    platform: PlatformTextDelivery,
    target: <PlatformTextDelivery as TextDelivery>::Prepared,
}

impl Delivery {
    fn prepare(
        mode: OutputMode,
        policy: TargetPolicy,
        timeout: Duration,
        delivery: &DeliveryFactory,
        cancel: &CancelToken,
    ) -> Result<Self, ChatError> {
        let platform = delivery.create(timeout).map_err(ChatError::Delivery)?;
        policy
            .confirm_front(&platform)
            .map_err(ChatError::Delivery)?;
        Ok(Self {
            target: platform
                .prepare(mode, || cancel.is_cancelled())
                .map_err(ChatError::Delivery)?,
            policy,
            platform,
        })
    }

    /// Types the reply at the target; a failure is reported, not fatal,
    /// because the reply itself still reaches the caller.
    fn deliver(
        self,
        text: &str,
        typing: &TypingTurns,
        control: &JobControl,
    ) -> Result<DeliveryOutcome, RpcErrorCode> {
        self.send(text, typing, control).map_err(|failed| {
            tracing::warn!(error = %error_chain(&failed), "the reply was not delivered");
            RpcErrorCode::from(&ChatError::Delivery(failed))
        })
    }

    fn send(
        self,
        text: &str,
        typing: &TypingTurns,
        control: &JobControl,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let cancel = control.cancellation();
        let _turn = typing.take(cancel)?;
        if !control.commit() {
            return Err(DeliveryError::Cancelled);
        }
        let text = self.platform.caret(&self.target).insert(text);
        self.policy
            .confirm_front(&self.platform)
            .and_then(|()| {
                self.platform
                    .deliver(&self.target, &text, || cancel.is_cancelled())
            })
            .and_then(|outcome| {
                if outcome == DeliveryOutcome::Inserted {
                    self.platform
                        .finish(&self.target, || cancel.is_cancelled())?;
                }
                Ok(outcome)
            })
    }
}

/// Typing takes turns across chats, prompt runs and saved text, so two texts
/// never interleave in one app. Only the typing holds a turn, never the
/// assistant's run before it.
///
/// The turn is a lock held across blocking work, because waiting is the point. Each delivery
/// limits how long a turn lasts: Linux with its timeout, macOS with compiled budgets on its field
/// checks. A separate typing thread can't do the typing, since a prepared macOS target holds
/// Accessibility handles that stay on the thread that made them.
#[derive(Default)]
struct TypingTurns(Mutex<()>);

impl TypingTurns {
    /// Waits for the text typing now, then refuses if cancelled meanwhile.
    fn take(&self, cancel: &CancelToken) -> Result<MutexGuard<'_, ()>, DeliveryError> {
        if cancel.is_cancelled() {
            return Err(DeliveryError::Cancelled);
        }
        // The lock guards no data, so a panic while typing leaves nothing
        // to repair.
        let turn = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if cancel.is_cancelled() {
            return Err(DeliveryError::Cancelled);
        }
        Ok(turn)
    }
}

fn resolve_directory(path: &Path) -> std::io::Result<PathBuf> {
    let workdir = path.canonicalize()?;
    if !workdir.metadata()?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "the assistant's working directory is not a directory",
        ));
    }
    Ok(workdir)
}

fn general_directory(home: &Path) -> Result<PathBuf, PrivateDirectoryError> {
    let mut path = home
        .canonicalize()
        .map_err(PrivateDirectoryError::Inspect)?;
    path.push(".aria");
    prepare_directory(&path)?;
    path.push("general");
    prepare_directory(&path)?;
    Ok(path)
}

fn require_directory(workdir: &Path) -> Result<(), ChatError> {
    if workdir.is_dir() {
        return Ok(());
    }
    Err(ChatError::Assistant(AssistantError::NoWorkdir(
        workdir.to_path_buf(),
    )))
}

/// When an operation began, and how long it has run, in milliseconds.
fn elapsed_ms((created, started): (SystemTime, Instant)) -> (u64, u64) {
    let created_at_ms = created
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    (created_at_ms, started.elapsed().as_millis() as u64)
}

/// Names a text without keeping its words.
fn fingerprint(text: &Quote) -> String {
    Sha256::digest(text.as_str().trim())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Answer {
    text: String,
    resume: Option<String>,
    delivered: Option<Result<DeliveryOutcome, RpcErrorCode>>,
}

fn replied(
    text: String,
    delivered: Option<Result<DeliveryOutcome, RpcErrorCode>>,
    history_entry_id: Option<u64>,
) -> ChatStageKind {
    ChatStageKind::Replied(ChatReply {
        text,
        delivery_error: delivered.and_then(Result::err),
        copied: matches!(delivered, Some(Ok(DeliveryOutcome::Copied))),
        history_entry_id,
    })
}

/// Nobody hears an unattended run, so it subscribes no sound. A connected
/// client asked to be told, and still is.
fn event_emitter(context: &Context<'_>, subscriptions: Arc<Subscriptions>) -> ChatEventEmitter {
    let local = context.attended.then_some(ChatSubscribers);
    ChatEventEmitter::subscribed_by(aria_assistant::chat::EVENT_THREAD, move |stage| {
        if let Some(local) = &local {
            local.observe(&stage);
        }
        subscriptions.broadcast(stage);
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::records::{CHAT_FOLDERS_FILE, OutdatedError, SESSION_FILE};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::mpsc::{Sender, channel};

    use crate::daemon::system_transcription::{CallNotes, Sessions};
    use aria_assistant::chat::Instructions;
    use aria_settings::PromptKind;
    use aria_voice::history::{HistoryContent, HistoryError};
    use aria_voice::speaker::{Replace, enrolled_at_microphone};

    use super::*;

    type ExecuteAssistant = dyn Fn(&ChatRuntime, Ticket, ChatJob, &JobControl) + Send + Sync;
    type DiscoverModels = dyn Fn(AssistantId, &CancelToken) -> Result<Vec<AssistantModel>, AssistantError>
        + Send
        + Sync;
    type CheckReady = dyn Fn(AssistantId, &CancelToken) -> AssistantStatus + Send + Sync;
    type DeliverText =
        dyn Fn(&DeliverCall, &JobControl) -> Result<DeliveryOutcome, ChatError> + Send + Sync;
    type SignInCli = dyn Fn(
            AssistantId,
            SignInMethod,
            &CancelToken,
            &mut dyn FnMut(SignInProgress),
        ) -> Result<(), SignInError>
        + Send
        + Sync;

    pub(in crate::daemon) struct AssistantOverrides {
        pub(super) execute: Box<ExecuteAssistant>,
        pub(in crate::daemon) models: Box<DiscoverModels>,
        pub(in crate::daemon) local_group: Box<dyn Fn() -> ModelGroup + Send + Sync>,
        pub(in crate::daemon) ready: Box<CheckReady>,
        /// `None` types for real.
        pub(in crate::daemon) deliver: Option<Box<DeliverText>>,
        pub(in crate::daemon) sign_in: Box<SignInCli>,
    }

    impl AssistantOverrides {
        pub(in crate::daemon) fn faking<A: Assistant + 'static>(
            assistant_factory: impl Fn(AssistantId) -> A + Send + Sync + 'static,
        ) -> Self {
            let assistant_factory = Arc::new(assistant_factory);
            let for_execution = Arc::clone(&assistant_factory);
            let for_models = Arc::clone(&assistant_factory);
            Self {
                execute: Box::new(move |runtime, ticket, job, cancel| {
                    let assistant_id = job.assistant_id();
                    runtime.execute_with(|_| for_execution(assistant_id), ticket, job, cancel);
                }),
                models: Box::new(move |assistant_id, cancel| {
                    for_models(assistant_id).models(cancel)
                }),
                local_group: Box::new(|| ModelGroup {
                    assistant_id: AssistantId::LocalModel,
                    status: AssistantStatus::NotConfigured {
                        fix: "choose a server",
                    },
                    sources: Vec::new(),
                }),
                ready: Box::new(move |assistant_id, cancel| {
                    assistant_factory(assistant_id).check_ready(cancel)
                }),
                deliver: None,
                sign_in: Box::new(|_assistant_id, _method, _cancel, _progress| Ok(())),
            }
        }
    }

    /// Records what it was asked and answers with a fresh id each turn.
    #[derive(Default)]
    pub(in crate::daemon) struct Log {
        pub(in crate::daemon) sessions: Vec<Option<String>>,
        pub(in crate::daemon) prompts: Vec<String>,
        /// How many of the next turns fail instead of replying.
        pub(in crate::daemon) failures: usize,
        /// Replaces the reply to a prompt.
        pub(in crate::daemon) reply: Option<String>,
        /// The title in the answer to a prompt that asks for one.
        pub(in crate::daemon) title: Option<String>,
        pub(in crate::daemon) shapes: Vec<AnswerShape>,
        /// A turn or prompt then ends only when it is cancelled, or after 5
        /// seconds.
        pub(in crate::daemon) waits_for_cancel: bool,
        /// Happens while the next turn or prompt runs.
        pub(in crate::daemon) meanwhile: Option<Box<dyn FnOnce() + Send>>,
    }

    fn happens(log: &Mutex<Log>) {
        let meanwhile = log
            .lock()
            .expect("the log is not poisoned")
            .meanwhile
            .take();
        if let Some(meanwhile) = meanwhile {
            meanwhile();
        }
    }

    fn waits(log: &Mutex<Log>, cancel: &CancelToken) -> Result<(), AssistantError> {
        let waits = log
            .lock()
            .expect("the log is not poisoned")
            .waits_for_cancel;
        let started = Instant::now();
        while waits && started.elapsed() < Duration::from_secs(5) {
            if cancel.is_cancelled() {
                return Err(AssistantError::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    pub(in crate::daemon) struct FakeAssistant(pub(in crate::daemon::chat) Arc<Mutex<Log>>);

    impl Assistant for FakeAssistant {
        type Session = FakeSession;

        fn sign_in(
            &self,
            _method: SignInMethod,
            _cancel: &CancelToken,
            _progress: &mut dyn FnMut(SignInProgress),
        ) -> Result<(), SignInError> {
            Err(SignInError::Unsupported)
        }

        fn models(&self, _cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError> {
            Ok(Vec::new())
        }

        fn check_ready(&self, _cancel: &CancelToken) -> AssistantStatus {
            AssistantStatus::Ready
        }

        fn open(&self, spec: SessionSpec<'_>) -> Self::Session {
            FakeSession {
                log: Arc::clone(&self.0),
                resume: spec.resume.map(str::to_owned),
            }
        }

        fn run_prompt(
            &self,
            request: &PromptRun<'_>,
            cancel: &CancelToken,
            _timeout: Duration,
        ) -> Result<PromptAnswer, AssistantError> {
            happens(&self.0);
            waits(&self.0, cancel)?;
            let mut log = self.0.lock().expect("the log is not poisoned");
            log.prompts.push(request.prompt());
            log.shapes.push(request.shape);
            Ok(PromptAnswer {
                text: log.reply.clone().unwrap_or_else(|| "Polished.".to_owned()),
                title: log
                    .title
                    .clone()
                    .filter(|_| request.shape == AnswerShape::TitledText),
            })
        }
    }

    pub(in crate::daemon) struct FakeSession {
        log: Arc<Mutex<Log>>,
        resume: Option<String>,
    }

    impl Session for FakeSession {
        fn prompt(
            &mut self,
            text: &str,
            steps: &mut dyn StepSink,
            cancel: &CancelToken,
            _timeout: Duration,
        ) -> Result<String, AssistantError> {
            happens(&self.log);
            waits(&self.log, cancel)?;
            let mut log = self.log.lock().expect("the log is not poisoned");
            log.sessions.push(self.resume.clone());
            log.prompts.push(text.to_owned());
            if log.failures > 0 {
                log.failures -= 1;
                return Err(AssistantError::Failed("down".to_owned()));
            }
            let turn = log.sessions.len();
            self.resume = Some(format!("session-{turn}"));
            steps.step(Step::Thinking);
            steps.step(Step::Reading);
            steps.step(Step::Reading);
            steps.step(Step::Searching);
            Ok(format!("reply {turn}"))
        }

        fn resume_id(&self) -> Option<&str> {
            self.resume.as_deref()
        }
    }

    pub(in crate::daemon) fn runtime_with<A: Assistant + 'static>(
        directory: &Path,
        assistant_factory: impl Fn(AssistantId) -> A + Send + Sync + 'static,
    ) -> (ChatRuntime, std::sync::mpsc::Receiver<ChatStage>) {
        let (runtime, received, _wake) = runtime_waking(directory, assistant_factory);
        (runtime, received)
    }

    impl ChatRuntime {
        /// The ask as the actor takes it.
        fn prepare_ask(&self, call: AskCall) -> Result<AskJob, ChatError> {
            let mut job = self.prepare_ask_with(call, &CancelToken::never())?;
            if let Some(started) = &mut job.started {
                started.is_taken = true;
            }
            Ok(job)
        }

        pub(in crate::daemon) fn tell_sessions(&mut self, events: SessionEventEmitter) {
            self.session_events = events;
        }

        pub(in crate::daemon) fn settings(&self) -> &SettingsStore {
            &self.settings
        }

        pub(in crate::daemon) fn cache(&self) -> &SettingsCache {
            &self.cache
        }

        pub(in crate::daemon) fn history(&self) -> &Arc<HistoryStore> {
            &self.history
        }

        pub(in crate::daemon) fn sessions(&self) -> Arc<Sessions> {
            Arc::new(Sessions::new(
                self.home.clone(),
                Arc::clone(&self.key),
                Arc::clone(&self.history),
                Arc::clone(&self.settings),
                Arc::clone(&self.records),
                self.session_events.clone(),
            ))
        }

        pub(in crate::daemon) fn call_notes(&self) -> Arc<CallNotes> {
            CallNotes::new(self.sessions(), Arc::clone(&self.settings))
        }
    }

    fn runtime_waking<A: Assistant + 'static>(
        directory: &Path,
        assistant_factory: impl Fn(AssistantId) -> A + Send + Sync + 'static,
    ) -> (
        ChatRuntime,
        std::sync::mpsc::Receiver<ChatStage>,
        mpsc::Receiver<()>,
    ) {
        let (events, received) = channel();
        let (wake, woken) = mpsc::channel(1);
        let cache = Arc::new(
            SettingsCache::open(
                aria_settings::default_path(directory),
                directory.to_path_buf(),
            )
            .expect("test settings"),
        );
        let runtime = ChatRuntime {
            home: directory.to_path_buf(),
            cli_config: CliConfig::default(),
            settings: Arc::new(SettingsStore::new(Arc::clone(&cache))),
            cache,
            history: Arc::new(HistoryStore::open(
                &directory.join(".aria/history"),
                Arc::new(StorageKey::for_tests()),
            )),
            stats: StatsRecorder::detached(),
            key: Arc::new(StorageKey::for_tests()),
            delivery: DeliveryFactory::detect(directory),
            emitter: ChatEventEmitter::subscribed_by("aria-test-chat-events", move |stage| {
                let _ = events.send(stage);
            }),
            memory_wake: Some(wake),
            records: Arc::new(ChatRecords::open(&directory.join("settings.toml"))),
            typing: TypingTurns::default(),
            session_events: SessionEventEmitter::unsubscribed(),
            assistant_overrides: Some(AssistantOverrides::faking(assistant_factory)),
        };
        (runtime, received, woken)
    }

    /// A home whose memory section is on, with a profile block written.
    fn home_with_memory() -> tempfile::TempDir {
        let home = tempfile::tempdir().expect("a temp home");
        std::fs::create_dir_all(home.path().join(".aria/memory")).expect("the memory directory");
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            "[memory]\nenabled = true\n",
        )
        .expect("the settings file");
        std::fs::write(
            home.path().join(".aria/memory/profile.md"),
            "## About the user\n- Is Sam\n",
        )
        .expect("the profile");
        home
    }

    fn turns(home: &Path, request: &ChatRequest) -> Vec<String> {
        let store = Store::open(
            &home.join(".aria/memory").join(DB_FILE),
            &aria_platform::sqlite::AtRest::for_tests(),
        )
        .expect("opens");
        store
            .turns(&request.memory_session().to_string(), 0, i64::MAX)
            .expect("reads")
    }

    fn enroll_owner(home: &Path) {
        aria_voice::speaker::ProfileStore::open(home.join(".aria/speakers"))
            .save(
                &aria_kit::speaker::enrolled_voice("sam", Role::Owner, vec![1.0]),
                aria_voice::speaker::Replace::Never,
            )
            .expect("the owner enrolls");
    }

    /// Asks for no delivery, because the test runtime's would type into the app in front.
    fn prompt_request(file: PathBuf) -> PromptRequest {
        PromptRequest {
            text: "um send it friday".to_owned(),
            name: "Polish".to_owned(),
            kind: PromptKind::Rewrite,
            instructions: PromptInstructions::File(file),
            assistant_id: AssistantId::ClaudeCode,
            model_id: None,
            application: None,
            tap_cancels: false,
            escape_cancels: false,
            output_mode: None,
        }
    }

    #[test]
    fn cancelling_either_readiness_check_cancels_sign_in() {
        use std::sync::atomic::{AtomicBool, Ordering};

        for after_login in [false, true] {
            for cancelled_check in [
                |_: &CancelToken| AssistantStatus::Unchecked(AssistantError::Cancelled),
                |cancel: &CancelToken| {
                    cancel.cancel();
                    AssistantStatus::Ready
                },
            ] {
                let home = tempfile::tempdir().unwrap();
                let (mut runtime, _events) =
                    runtime_with(home.path(), logging_assistants(&Arc::default()));
                let overrides = runtime.assistant_overrides.as_mut().unwrap();
                let logged_in = Arc::new(AtomicBool::new(false));
                let checked = Arc::clone(&logged_in);
                overrides.ready = Box::new(move |_, cancel| {
                    if after_login && !checked.load(Ordering::SeqCst) {
                        return AssistantStatus::SignedOut { fix: "sign in" };
                    }
                    cancelled_check(cancel)
                });
                let started = Arc::clone(&logged_in);
                overrides.sign_in = Box::new(move |_, _, _, _| {
                    started.store(true, Ordering::SeqCst);
                    Ok(())
                });

                let result = runtime.sign_in(
                    AssistantId::Codex,
                    SignInMethod::Browser,
                    &CancelToken::new(),
                    &mut |_| {},
                );

                assert_eq!(logged_in.load(Ordering::SeqCst), after_login);
                assert!(matches!(result, Err(SignInError::Cancelled)), "{result:?}");
            }
        }
    }

    #[test]
    fn a_chat_into_a_missing_workdir_is_refused_as_invalid() {
        let home = tempfile::tempdir().unwrap();
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let missing = home.path().join("gone");

        let error = runtime
            .prepare_ask(call("hello", &missing))
            .expect_err("a missing workdir is refused");

        assert!(matches!(
            error,
            ChatError::Assistant(AssistantError::NoWorkdir(ref path)) if *path == missing
        ));
        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::InvalidRequest);
    }

    #[test]
    fn chat_models_are_bound_at_admission_and_request_overrides_win() {
        use aria_settings::SettingsPatch;
        let home = tempfile::tempdir().unwrap();
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        runtime
            .settings
            .modify(SettingsPatch {
                assistant_models: [
                    (AssistantId::ClaudeCode, "claude-first".to_owned()),
                    (AssistantId::Codex, "codex-first".to_owned()),
                ]
                .into(),
                ..Default::default()
            })
            .unwrap();
        let admitted = runtime.prepare_ask(call("hello", home.path())).unwrap();
        let written = runtime
            .settings
            .modify(SettingsPatch {
                assistant_models: [(AssistantId::ClaudeCode, "claude-later".to_owned())].into(),
                ..Default::default()
            })
            .unwrap()
            .revision;
        assert_eq!(admitted.model_id.as_deref(), Some("claude-first"));
        let explicit = runtime
            .prepare_ask(AskCall {
                assistant_id: AssistantId::Codex,
                model_id: Some("request-model".to_owned()),
                ..call("hello", home.path())
            })
            .unwrap();
        assert_eq!(explicit.model_id.as_deref(), Some("request-model"));
        let codex = runtime
            .prepare_ask(AskCall {
                assistant_id: AssistantId::Codex,
                ..call("hello", home.path())
            })
            .unwrap();
        assert_eq!(codex.model_id.as_deref(), Some("codex-first"));
        assert_eq!(runtime.settings.snapshot().unwrap().revision, written);
    }

    #[test]
    fn the_local_models_server_is_bound_at_admission() {
        use aria_settings::SettingsPatch;
        let home = tempfile::tempdir().unwrap();
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let server = |port: u16| {
            LocalProvider::new(&format!("http://127.0.0.1:{port}/v1/chat/completions")).unwrap()
        };
        let point_at = |port| {
            runtime
                .settings
                .modify(SettingsPatch {
                    provider_endpoint: Some(Some(server(port))),
                    ..Default::default()
                })
                .unwrap();
        };
        point_at(11434);
        let local = AskCall {
            assistant_id: AssistantId::LocalModel,
            ..call("hello", home.path())
        };
        let admitted = ChatJob::Ask(runtime.prepare_ask(local).unwrap());
        let one_off = PromptCall {
            input: PromptInput::Text("hello".to_owned()),
            prompt: PromptChoice::OneOff(
                aria_assistant::chat::Instructions::new("Polish it.".to_owned()).unwrap(),
            ),
            application: None,
            tap_cancels: false,
            escape_cancels: false,
            output_mode: None,
        };
        let prompt = ChatJob::Prompt(runtime.prepare_prompt(one_off).unwrap());

        point_at(1234);

        assert_eq!(admitted.provider(), Some(&server(11434)));
        assert_eq!(prompt.provider(), Some(&server(11434)));
    }

    #[test]
    fn a_local_model_ask_reaches_the_server_it_was_admitted_with() {
        use aria_settings::SettingsPatch;
        let home = tempfile::tempdir().unwrap();
        let (mut runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        runtime.assistant_overrides = None;
        let hanging_up = || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (hit, hits) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let _ = hit.send(());
                    drop(stream);
                }
            });
            let server =
                LocalProvider::new(&format!("http://{address}/v1/chat/completions")).unwrap();
            (server, hits)
        };
        let (admitted_server, admitted_hits) = hanging_up();
        let (later_server, later_hits) = hanging_up();
        let point_at = |server: &LocalProvider| {
            runtime
                .settings
                .modify(SettingsPatch {
                    provider_endpoint: Some(Some(server.clone())),
                    ..Default::default()
                })
                .unwrap();
        };
        point_at(&admitted_server);
        let job = runtime
            .prepare_ask(AskCall {
                assistant_id: AssistantId::LocalModel,
                model_id: Some("qwen".to_owned()),
                ..call("hello", home.path())
            })
            .unwrap();
        point_at(&later_server);

        run(&runtime, &events, 1, job);

        assert!(
            admitted_hits.try_recv().is_ok(),
            "the admitted server is asked"
        );
        assert!(later_hits.try_recv().is_err(), "the current server is not");
    }

    #[test]
    fn prompts_and_chat_targets_share_the_saved_assistant() {
        use aria_settings::{Prompt, PromptId, Prompts, SettingsPatch};

        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            "[assistant]\nworkdir = '~'\n",
        )
        .unwrap();
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let prompt = Prompt::new(
            PromptId::new("polish").unwrap(),
            "Polish".to_owned(),
            PromptKind::Rewrite,
            home.path().join("polish.md"),
            true,
            None,
        )
        .unwrap();
        runtime
            .settings
            .modify(SettingsPatch {
                assistant_id: Some(AssistantId::Codex),
                assistant_models: [
                    (AssistantId::ClaudeCode, "claude-choice".to_owned()),
                    (AssistantId::Codex, "codex-choice".to_owned()),
                ]
                .into(),
                prompts: Some(Prompts::new(vec![prompt]).unwrap()),
                ..Default::default()
            })
            .unwrap();
        let call = || PromptCall {
            input: PromptInput::Text("hi".to_owned()),
            prompt: PromptChoice::Stored(PromptId::new("polish").unwrap()),
            application: None,
            tap_cancels: false,
            escape_cancels: false,
            output_mode: None,
        };
        assert_eq!(
            runtime.prepare_prompt(call()).unwrap().request.assistant_id,
            AssistantId::Codex
        );
        assert_eq!(
            runtime.resolve_target().unwrap().assistant_id,
            AssistantId::Codex
        );
        let admitted = runtime.prepare_prompt(call()).unwrap().request;
        assert_eq!(admitted.model_id.as_deref(), Some("codex-choice"));
        runtime
            .settings
            .modify(SettingsPatch {
                assistant_id: Some(AssistantId::ClaudeCode),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            runtime.prepare_prompt(call()).unwrap().request.assistant_id,
            AssistantId::ClaudeCode
        );
        assert_eq!(
            runtime.resolve_target().unwrap().assistant_id,
            AssistantId::ClaudeCode
        );
        assert_eq!(admitted.assistant_id, AssistantId::Codex);
        assert_eq!(admitted.model_id.as_deref(), Some("codex-choice"));
        assert_eq!(
            runtime
                .prepare_prompt(call())
                .unwrap()
                .request
                .model_id
                .as_deref(),
            Some("claude-choice")
        );
    }

    #[test]
    fn a_prompt_request_names_only_a_stored_prompt_that_is_on() {
        use aria_settings::{Prompt, PromptId, Prompts, SettingsPatch};

        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let prompt = |id: &str, enabled| {
            Prompt::new(
                PromptId::new(id).expect("id"),
                id.to_owned(),
                PromptKind::Rewrite,
                home.path().join(format!("{id}.md")),
                enabled,
                None,
            )
            .expect("prompt")
        };
        let prompts =
            Prompts::new(vec![prompt("on", true), prompt("off", false)]).expect("prompts");
        runtime
            .settings
            .modify(SettingsPatch {
                prompts: Some(prompts),
                ..SettingsPatch::default()
            })
            .expect("stored");

        let call = |id: &str| PromptCall {
            input: PromptInput::Text("hi".to_owned()),
            prompt: PromptChoice::Stored(PromptId::new(id).expect("id")),
            application: None,
            tap_cancels: false,
            escape_cancels: false,
            output_mode: None,
        };
        let request = runtime
            .prepare_prompt(call("on"))
            .expect("an enabled prompt")
            .request;
        assert_eq!(
            request.instructions,
            PromptInstructions::File(home.path().join("on.md"))
        );
        assert!(matches!(
            runtime.prepare_prompt(call("off")),
            Err(ChatError::PromptOff)
        ));
        let gone = runtime.prepare_prompt(call("gone"));
        assert!(matches!(gone, Err(ChatError::UnknownPrompt)));
        assert_eq!(
            gone.as_ref().map_err(RpcErrorCode::from).err(),
            Some(RpcErrorCode::PromptMissing)
        );
        for id in ["off", "gone"] {
            let guide = ChatGuide::Prompt(PromptId::new(id).unwrap());
            let error = runtime
                .prepare_ask(guided_call(home.path(), guide))
                .expect_err("a disabled or missing prompt cannot start a chat");
            assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::PromptMissing);
        }
    }

    #[test]
    fn a_prompt_run_for_an_app_no_longer_in_front_never_reaches_the_assistant() {
        let home = tempfile::tempdir().expect("a temp home");
        let file = prompt_file(home.path(), "Fix grammar.");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));
        let request = PromptJob::from(PromptRequest {
            application: Some(ApplicationId::new("com.example.left-behind").expect("id")),
            output_mode: Some(OutputMode::InsertOrCopy),
            ..prompt_request(file)
        });

        let error = runtime
            .run_prompt(
                &FakeAssistant(Arc::clone(&log)),
                &request,
                runtime.enabled_records().expect("settings").history,
                &JobControl::never(),
            )
            .expect_err("the app the chord was pressed in is not in front");

        assert!(matches!(
            error,
            ChatError::Delivery(DeliveryError::TargetChanged)
        ));
        assert!(log.lock().unwrap().prompts.is_empty(), "nothing was sent");
    }

    #[test]
    fn typing_takes_turns_and_a_cancel_while_waiting_types_nothing() {
        let turns = Arc::new(TypingTurns::default());
        let first = turns.take(&CancelToken::never()).expect("the first turn");
        let cancel = CancelToken::new();
        let waiting = {
            let (turns, cancel) = (Arc::clone(&turns), cancel.clone());
            std::thread::spawn(move || turns.take(&cancel).map(drop))
        };

        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !waiting.is_finished(),
            "the second waits while the first types"
        );
        cancel.cancel();
        drop(first);

        let second = waiting.join().expect("the waiting thread ends");
        assert!(
            matches!(second, Err(DeliveryError::Cancelled)),
            "{second:?}"
        );
        assert!(
            turns.take(&CancelToken::never()).is_ok(),
            "the turn is free again"
        );
    }

    #[test]
    fn a_delivery_types_only_into_the_app_it_names() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));

        let error = runtime
            .deliver(
                &DeliverCall {
                    text: "Polished.".to_owned(),
                    application: Some(ApplicationId::new("com.example.left-behind").expect("id")),
                    output_mode: OutputMode::InsertOrCopy,
                },
                &JobControl::never(),
            )
            .expect_err("the named app is not in front");

        assert!(matches!(
            error,
            ChatError::Delivery(DeliveryError::TargetChanged)
        ));
    }

    #[test]
    fn a_prompt_run_without_an_output_mode_replies_without_checking_or_typing() {
        let home = home_with_memory();
        let file = prompt_file(home.path(), "Fix grammar.");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));
        let request = PromptJob::from(PromptRequest {
            application: Some(ApplicationId::new("com.example.left-behind").expect("id")),
            ..prompt_request(file)
        });

        let reply = runtime
            .run_prompt(
                &FakeAssistant(Arc::clone(&log)),
                &request,
                runtime.enabled_records().expect("settings").history,
                &JobControl::never(),
            )
            .expect("a run that types nothing needs no app in front");

        assert_eq!(
            reply,
            ChatStageKind::Replied(ChatReply {
                text: "Polished.".to_owned(),
                delivery_error: None,
                copied: false,
                history_entry_id: None,
            })
        );
    }

    #[test]
    fn a_prompt_run_hands_one_fresh_run_the_instructions_then_the_transcript() {
        let home = home_with_memory();
        let instructions = prompt_file(home.path(), "Fix grammar.");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));

        let answer = runtime
            .prompt_answer(
                &FakeAssistant(Arc::clone(&log)),
                &prompt_request(instructions),
                Duration::from_secs(5),
                &CancelToken::never(),
            )
            .expect("the run succeeds");

        assert_eq!(answer.text, "Polished.");
        let log = log.lock().unwrap();
        assert!(log.sessions.is_empty(), "no chat was opened");
        let [prompt] = log.prompts.as_slice() else {
            panic!("one run: {:?}", log.prompts);
        };
        assert!(prompt.starts_with("Fix grammar."), "{prompt}");
        assert!(prompt.contains("um send it friday"), "{prompt}");
        assert!(!prompt.contains("Is Sam"), "memory stays out: {prompt}");
    }

    #[test]
    fn a_signed_out_prompt_run_says_so() {
        let home = home_with_memory();
        let instructions = prompt_file(home.path(), "Fix grammar.");
        let (runtime, _events) = runtime_with(home.path(), |_assistant_id| FailingAssistant {
            signed_out: true,
        });

        let error = runtime
            .prompt_answer(
                &FailingAssistant { signed_out: true },
                &prompt_request(instructions),
                Duration::from_secs(5),
                &CancelToken::never(),
            )
            .expect_err("the assistant is signed out");

        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::AssistantSignedOut);
        assert_eq!(error.to_string(), "Claude Code isn't signed in; sign in");
    }

    #[test]
    fn a_prompt_run_without_its_file_never_reaches_the_assistant() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));

        let error = runtime
            .prompt_answer(
                &FakeAssistant(Arc::clone(&log)),
                &prompt_request(home.path().join("moved.md")),
                Duration::from_secs(5),
                &CancelToken::never(),
            )
            .expect_err("the file is missing");

        assert!(matches!(error, ChatError::Instructions(_)));
        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::PromptUnreadable);
        assert!(log.lock().unwrap().prompts.is_empty());
    }

    #[test]
    fn memory_off_records_nothing_and_changes_no_prompt() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));

        run(&runtime, &events, 1, request("hello", home.path(), false));

        assert_eq!(log.lock().unwrap().prompts, ["hello"]);
        assert!(!home.path().join(".aria/memory").exists());
    }

    #[test]
    fn memory_on_shows_the_profile_and_keeps_a_typed_chat_out() {
        let home = home_with_memory();
        enroll_owner(home.path());
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events, mut woken) = runtime_waking(home.path(), logging_assistants(&log));
        let typed = request("hello", home.path(), false);

        run(&runtime, &events, 1, typed.clone());

        assert_eq!(
            log.lock().unwrap().prompts,
            ["## About the user\n- Is Sam\n\nhello"]
        );
        assert!(turns(home.path(), &typed).is_empty());
        assert!(woken.try_recv().is_err());
    }

    #[test]
    fn a_chat_in_the_owners_voice_is_kept_and_wakes_the_backlog() {
        let home = home_with_memory();
        enroll_owner(home.path());
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events, mut woken) = runtime_waking(home.path(), logging_assistants(&log));
        let heard = ChatRequest {
            own_voice: true,
            ..request("hello", home.path(), false)
        };

        run(&runtime, &events, 1, heard.clone());

        assert_eq!(turns(home.path(), &heard), ["hello"]);
        assert!(woken.try_recv().is_ok());
    }

    #[test]
    fn memory_keeps_an_assistants_asks_in_one_directory_together_across_chats() {
        let home = home_with_memory();
        enroll_owner(home.path());
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let heard = |text: &str, session: &str| ChatRequest {
            own_voice: true,
            ..named(text, session, home.path())
        };
        let first = heard("one", "first");

        run(&runtime, &events, 1, first.clone());
        run(&runtime, &events, 2, heard("two", "second"));

        assert_eq!(turns(home.path(), &first), ["one", "two"]);
    }

    #[test]
    fn without_an_enrolled_owner_nothing_is_kept() {
        let home = home_with_memory();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events, mut woken) = runtime_waking(home.path(), logging_assistants(&log));
        let heard = ChatRequest {
            own_voice: true,
            ..request("hello", home.path(), false)
        };

        run(&runtime, &events, 1, heard.clone());

        assert!(turns(home.path(), &heard).is_empty());
        assert!(woken.try_recv().is_err());
    }

    pub(in crate::daemon::chat) fn chats(runtime: &ChatRuntime) -> Vec<HistoryEntry> {
        runtime
            .history
            .list(aria_voice::history::HistoryQuery {
                section: Some(aria_voice::history::HistorySection::Chat),
                query: String::new(),
                before_id: None,
                limit: 100,
                collapse_chats: false,
            })
            .expect("history lists")
            .entries
    }

    #[test]
    fn a_replied_chat_is_saved_with_the_question_as_asked_and_its_reply() {
        let home = home_with_memory();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));

        let reply = replied(run(
            &runtime,
            &events,
            1,
            request("When?", home.path(), false),
        ));

        let saved = chats(&runtime);
        let [saved] = saved.as_slice() else {
            panic!("one chat, got {}", saved.len());
        };
        assert_eq!(saved.text, "When?", "the memory profile stays out");
        assert_eq!(
            saved.content,
            HistoryContent::Ask {
                reply: Some(reply),
                chat: None
            },
            "a directory's own chat is no named one"
        );
        assert_eq!(saved.project.as_deref(), Some(home.path()));
        let chat = runtime
            .history
            .recall("session-1", 1024)
            .expect("history reads");
        let ids: Vec<u64> = chat.iter().map(|ask| ask.id).collect();
        assert_eq!(ids, [saved.id], "filed under its chat");
    }

    #[test]
    fn only_an_answered_ask_counts_while_stats_are_on() {
        use aria_settings::SettingsPatch;
        let home = home_without_history();
        let log = Arc::new(Mutex::new(Log::default()));
        let (mut runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let (stats, mut recorded) = StatsRecorder::recorded();
        runtime.stats = stats;
        let ask = |ticket| {
            let request = request("When?", home.path(), false);
            run(&runtime, &events, ticket, request)
        };

        replied(ask(1));
        assert_eq!(recorded.usage(), [], "stats follow history, which is off");

        runtime
            .settings
            .modify(SettingsPatch {
                stats_enabled: Some(true),
                ..Default::default()
            })
            .expect("stats turn on");
        replied(ask(2));
        assert_eq!(recorded.usage(), [Usage::ask()]);

        log.lock().expect("the log is not poisoned").failures = 1;
        assert!(matches!(ask(3), ChatStageKind::Failed { .. }));
        let file = home.path().join("polish.md");
        std::fs::write(&file, "Polish it.").expect("the prompt file");
        let prompt = ChatJob::Prompt(PromptJob::from(prompt_request(file)));
        runtime.execute(Ticket(4), prompt, &JobControl::never());
        assert_eq!(recorded.usage(), []);
    }

    #[test]
    fn a_named_ask_saves_its_chat_and_its_reply_names_the_entry() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));

        let ChatStageKind::Replied(reply) =
            run(&runtime, &events, 1, named("When?", "first", home.path()))
        else {
            panic!("the ask replies");
        };

        let saved = chats(&runtime);
        let [saved] = saved.as_slice() else {
            panic!("one chat, got {}", saved.len());
        };
        assert_eq!(saved.content.chat(), Some(&named_key("first")));
        assert_eq!(reply.history_entry_id, Some(saved.id));
    }

    fn guided_call(workdir: &Path, guide: ChatGuide) -> AskCall {
        AskCall {
            chat: ChatChoice::Guided {
                workdir: workdir.to_path_buf(),
                guide,
            },
            ..call("Ship Friday", workdir)
        }
    }

    #[test]
    fn a_guide_reaches_only_the_first_turn_and_never_the_saved_question() {
        let home = tempfile::tempdir().unwrap();
        let log = Arc::default();
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let id = PromptId::new("polish").unwrap();
        let prompt = Prompt::new(
            id.clone(),
            "Polish".to_owned(),
            PromptKind::Rewrite,
            prompt_file(home.path(), "Make it formal.\n"),
            true,
            None,
        )
        .unwrap();
        runtime
            .settings
            .modify(aria_settings::SettingsPatch {
                prompts: Some(Prompts::new(vec![prompt]).unwrap()),
                ..Default::default()
            })
            .unwrap();

        let job = runtime
            .prepare_ask(guided_call(home.path(), ChatGuide::Prompt(id)))
            .unwrap();
        let chat = job.chat().unwrap();
        assert_eq!(chat.name.as_str(), "Ship Friday");
        assert_eq!(job.text(), "Ship Friday");
        let reply = replied(run(&runtime, &events, 1, job));
        assert_eq!(
            SavedHistory {
                history: Some(&runtime.history),
            }
            .recall("session-1"),
            Recalled {
                quote: None,
                asks: vec![Ask {
                    request: "Ship Friday".to_owned(),
                    reply,
                }],
            }
        );
        let next = runtime.prepare_ask(named_call(&chat.name, None)).unwrap();
        replied(run(&runtime, &events, 2, next));
        let log = log.lock().unwrap();
        assert_eq!(log.prompts, ["Make it formal.\n\nShip Friday", "hello"]);
        assert_eq!(log.sessions, [None, Some("session-1".to_owned())]);
    }

    fn skill_runtime(home: &Path) -> (ChatRuntime, std::sync::mpsc::Receiver<ChatStage>) {
        let binary = home.join("assistant");
        write_cli(
            &binary,
            br#"#!/bin/sh
set -eu
/bin/cat > "$0.input"
printf '%s\n' "$@" > "$0.args"
case "$*" in
    *"mcp list --json") echo '[]' ;;
    *"exec "*)
        echo '{"type":"thread.started","thread_id":"c"}'
        echo '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"done"}}'
        echo '{"type":"turn.completed"}' ;;
    *"--agent "*)
        echo '{"event":"init","conversation_id":"A","init":{"agent":"aria","permission_mode":"request-review"}}'
        echo '{"event":"result","result":{"status":"SUCCESS","conversation_id":"A","num_turns":1,"response":"done"}}' ;;
    *"--plugin-dir "*)
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --append-system-prompt-file) /bin/cat "$2" > "$0.memory" ;;
                --plugin-dir) test -f "$2/skills/draft/SKILL.md" ;;
            esac
            shift
        done
        echo '{"type":"result","is_error":false,"result":"done","session_id":"C"}' ;;
    *) exit 9 ;;
esac
"#,
        );
        let root = home.to_path_buf();
        runtime_with(home, move |id| {
            CliAssistant::for_id(id, &root, &CliConfig::default())
                .unwrap()
                .with_binary(binary.clone())
        })
    }

    fn write_skill(directory: &Path, text: &str) {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(directory.join("SKILL.md"), text).unwrap();
    }

    #[test]
    fn a_skill_is_checked_in_the_asks_folder_before_the_chat_is_named() {
        let (home, project) = home_with_project(true);
        let (runtime, events) = skill_runtime(home.path());
        write_skill(&home.path().join(".claude/skills/draft"), "Write a draft.");
        let (assistant, names) = runtime.chat_skills(&CancelToken::never()).unwrap();
        assert_eq!(assistant, AssistantId::ClaudeCode);
        assert_eq!(names, ["draft"]);

        std::fs::create_dir(project.join(".claude")).unwrap();
        std::fs::write(
            project.join(".claude/settings.json"),
            r#"{"skillOverrides":{"draft":"off"}}"#,
        )
        .unwrap();
        let guided = |workdir: &Path| guided_call(workdir, ChatGuide::Skill("draft".to_owned()));
        let refused = runtime.prepare_ask(guided(&project)).unwrap_err();
        assert_eq!(RpcErrorCode::from(&refused), RpcErrorCode::PromptMissing);
        assert!(
            runtime
                .chat_skills(&CancelToken::never())
                .unwrap()
                .1
                .is_empty()
        );
        std::fs::write(project.join(".claude/settings.json"), "invalid").unwrap();
        assert!(runtime.prepare_ask(guided(&project)).is_err());
        let job = runtime.prepare_ask(guided(home.path())).unwrap();
        assert_eq!(job.chat(), Some(named_key("Ship Friday")));
        replied(run(&runtime, &events, 1, job));
        assert_eq!(
            std::fs::read_to_string(home.path().join("assistant.input")).unwrap(),
            "/aria:draft Ship Friday"
        );
        assert_eq!(chats(&runtime)[0].text, "Ship Friday");
    }

    #[test]
    fn claude_gets_memory_but_only_the_question_becomes_skill_arguments() {
        let home = home_with_memory();
        let (runtime, events) = skill_runtime(home.path());
        write_skill(
            &home.path().join(".claude/skills/draft"),
            "Write about $ARGUMENTS.",
        );
        let job = runtime
            .prepare_ask(guided_call(home.path(), ChatGuide::Skill("draft".into())))
            .unwrap();
        replied(run(&runtime, &events, 1, job));

        let read = |file| std::fs::read_to_string(home.path().join(file)).unwrap();
        assert_eq!(read("assistant.input"), "/aria:draft Ship Friday");
        assert_eq!(read("assistant.memory"), "## About the user\n- Is Sam");
        let args = read("assistant.args");
        assert!(!args.contains("Is Sam") && !args.contains("Ship Friday"));
        let profile = args
            .lines()
            .skip_while(|arg| *arg != "--append-system-prompt-file")
            .nth(1)
            .unwrap();
        assert!(!Path::new(profile).exists());
    }

    #[test]
    fn a_queued_skill_must_still_be_invocable_in_the_staged_snapshot() {
        for (id, root, settings) in [
            (AssistantId::ClaudeCode, ".claude", ".claude/settings.json"),
            (
                AssistantId::Antigravity,
                ".agents",
                ".gemini/config/skills.json",
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            let (runtime, events) = skill_runtime(home.path());
            let skills = home.path().join(root).join("skills");
            let draft = skills.join("draft/SKILL.md");
            let enabled = "---\ndescription: Write\n---\nDraft it.";
            std::fs::create_dir_all(skills.join("draft")).unwrap();
            write_skill(&skills.join("brief"), enabled);
            for ticket in 1..=3 {
                std::fs::write(&draft, enabled).unwrap();
                let job = runtime
                    .prepare_ask(AskCall {
                        assistant_id: id,
                        ..guided_call(home.path(), ChatGuide::Skill("draft".into()))
                    })
                    .unwrap();
                match ticket {
                    1 => std::fs::remove_file(&draft).unwrap(),
                    2 => std::fs::write(
                        &draft,
                        "---\ndescription: Write\nuser-invocable: false\n---\nAutomatic only.",
                    )
                    .unwrap(),
                    _ => {
                        let path = home.path().join(settings);
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                        std::fs::write(path, "invalid").unwrap();
                    }
                }
                let outcome = run(&runtime, &events, ticket, job);
                let expected = if ticket == 3 {
                    RpcErrorCode::AssistantFailed
                } else {
                    RpcErrorCode::PromptMissing
                };
                assert!(
                    matches!(
                        outcome,
                        ChatStageKind::Failed {
                            code,
                            ..
                        } if code == expected
                    ),
                    "{id:?}: {outcome:?}"
                );
                assert!(!home.path().join("assistant.input").exists());
            }
        }
    }

    #[test]
    fn a_skill_targets_the_requested_assistant_and_never_a_local_model() {
        let home = tempfile::tempdir().unwrap();
        let (runtime, events) = skill_runtime(home.path());
        let skill = home.path().join(".agents/skills/draft");
        write_skill(
            &skill,
            "---\nname: draft\ndescription: Draft a note\n---\nWrite a draft.",
        );
        let guided = |assistant_id| AskCall {
            assistant_id,
            ..guided_call(home.path(), ChatGuide::Skill("draft".to_owned()))
        };
        for assistant_id in [AssistantId::LocalModel, AssistantId::ClaudeCode] {
            assert!(matches!(
                runtime.prepare_ask(guided(assistant_id)),
                Err(ChatError::GuideUnavailable)
            ));
        }
        let codex = runtime.prepare_ask(guided(AssistantId::Codex)).unwrap();
        replied(run(&runtime, &events, 1, codex));
        let input = home.path().join("assistant.input");
        assert_eq!(
            std::fs::read_to_string(&input).unwrap(),
            format!(
                "[$draft]({}/SKILL.md) Ship Friday",
                skill.canonicalize().unwrap().display()
            )
        );
        let antigravity = runtime
            .prepare_ask(guided(AssistantId::Antigravity))
            .unwrap();
        replied(run(&runtime, &events, 2, antigravity));
        let event: serde_json::Value =
            serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
        assert!(
            event["message"]["content"]
                .as_str()
                .unwrap()
                .ends_with("Use the Aria guide draft.md.\n\nShip Friday")
        );
    }

    fn notes_quoted() -> Quoted {
        Quoted {
            text: launch_notes(),
            entry: None,
        }
    }

    fn launch_notes() -> Quote {
        Quote::new("Launch notes\nShip Friday.".to_owned()).expect("a valid quote")
    }

    fn quoted_call(workdir: &Path) -> AskCall {
        AskCall {
            chat: ChatChoice::Start {
                workdir: workdir.to_path_buf(),
                quote: Some(notes_quoted()),
            },
            ..call("make it shorter", workdir)
        }
    }

    #[test]
    fn a_chat_started_from_a_quote_is_named_after_it_asks_about_it_and_saves_it() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));

        let job = runtime
            .prepare_ask(quoted_call(home.path()))
            .expect("the chat starts");
        let chat = job.chat().expect("a started ask names its chat");
        let reply = replied(run(&runtime, &events, 1, job));

        assert_eq!(chat.name.as_str(), "Launch notes");
        assert_eq!(
            log.lock().expect("the log is not poisoned").prompts,
            ["<quote>\nLaunch notes\nShip Friday.\n</quote>\n\nmake it shorter"]
        );
        let saved = chats(&runtime);
        let [saved] = saved.as_slice() else {
            panic!("one chat, got {}", saved.len());
        };
        assert_eq!(saved.text, "make it shorter", "the question stays apart");
        assert_eq!(
            runtime.history.chat_quote(&chat).expect("history reads"),
            Some(launch_notes()),
            "the chat keeps the quote"
        );
        let recalled = SavedHistory {
            history: Some(&runtime.history),
        }
        .recall("session-1");
        assert_eq!(
            recalled,
            Recalled {
                quote: Some(launch_notes()),
                asks: vec![Ask {
                    request: "make it shorter".to_owned(),
                    reply,
                }],
            },
            "the quote leads the asks, whatever the recall budget"
        );
    }

    #[test]
    fn a_started_chats_quote_leads_each_new_session_even_after_a_failed_first_ask_and_a_rename() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log {
            failures: 1,
            ..Log::default()
        }));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let job = runtime
            .prepare_ask(quoted_call(home.path()))
            .expect("the chat starts");
        let chat = job.chat().expect("a started ask names its chat");
        assert!(matches!(
            run(&runtime, &events, 1, job),
            ChatStageKind::Failed { .. }
        ));
        let renamed = runtime
            .rename_chat(&chat, ChatName::new("Trip").expect("a valid name"))
            .expect("the chat is renamed");

        replied(named_turn(
            &runtime,
            &events,
            2,
            &renamed,
            home.path(),
            false,
        ));
        named_turn(&runtime, &events, 3, &renamed, home.path(), false);

        let quoted =
            |question| format!("<quote>\nLaunch notes\nShip Friday.\n</quote>\n\n{question}");
        assert_eq!(
            log.lock().expect("the log is not poisoned").prompts,
            [
                quoted("make it shorter"),
                quoted("again"),
                "again".to_owned()
            ]
        );
    }

    #[test]
    fn a_started_chat_never_resumes_a_session_a_dropped_chat_left_under_its_name() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let left = ChatKey {
            assistant_id: AssistantId::ClaudeCode,
            name: ChatName::new("Launch notes").expect("a valid name"),
        };
        runtime
            .records
            .sessions
            .record(SessionKey::named(&left), "dropped")
            .expect("records");
        let job = runtime
            .prepare_ask(quoted_call(home.path()))
            .expect("the chat starts");
        assert_eq!(job.chat(), Some(left.clone()));
        drop(job); // Cancelled before its turn came.

        named_turn(&runtime, &events, 2, &left, home.path(), false);

        assert_eq!(
            log.lock().expect("the log is not poisoned").sessions,
            [None],
            "the next ask doesn't resume the dropped chat's session"
        );
    }

    #[test]
    fn turning_history_off_after_a_saved_ask_keeps_the_quote_for_new_sessions() {
        use aria_settings::SettingsPatch;
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let job = runtime
            .prepare_ask(quoted_call(home.path()))
            .expect("the chat starts");
        let chat = job.chat().expect("a started ask names its chat");
        replied(run(&runtime, &events, 1, job));
        runtime
            .settings
            .modify(SettingsPatch {
                history_enabled: Some(false),
                ..Default::default()
            })
            .expect("history turns off");

        named_turn(&runtime, &events, 2, &chat, home.path(), true);

        assert_eq!(
            log.lock().expect("the log is not poisoned").prompts[1],
            "<quote>\nLaunch notes\nShip Friday.\n</quote>\n\nagain"
        );
    }

    #[test]
    fn a_chat_whose_session_record_cant_be_cleared_doesnt_start_or_keep_its_name() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        // A folder where the record file goes, so reading it fails.
        std::fs::create_dir(home.path().join(SESSION_FILE)).expect("a folder in the way");

        assert!(runtime.prepare_ask(quoted_call(home.path())).is_err());

        let name = ChatName::new("Launch notes").expect("a valid name");
        assert!(matches!(
            folder_of(&runtime, named_call(&name, None)),
            Err(ChatError::UnknownChat)
        ));
    }

    #[test]
    fn with_history_off_folder_records_contain_neither_questions_nor_quotes() {
        let home = home_without_history();
        let (runtime, _) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let plain = start(&runtime, home.path());
        let quoted = runtime
            .prepare_ask(quoted_call(home.path()))
            .unwrap()
            .chat()
            .unwrap();
        assert_ne!(plain, quoted);
        let record = std::fs::read_to_string(home.path().join(CHAT_FOLDERS_FILE)).unwrap();
        assert!(!record.contains("hello"));
        assert!(!record.contains("Launch notes"));
    }

    #[test]
    fn a_reused_chat_name_never_sends_the_dropped_chats_quote() {
        let home = home_without_history();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let first = runtime.prepare_ask(quoted_call(home.path())).unwrap();
        let dropped = first.chat().unwrap();
        replied(run(&runtime, &events, 1, first));
        runtime
            .records
            .folders
            .forget(&SessionKey::named(&dropped))
            .unwrap();

        let fresh = start(&runtime, home.path());
        assert_eq!(fresh, dropped);
        replied(named_turn(&runtime, &events, 2, &fresh, home.path(), false));
        assert_eq!(log.lock().unwrap().prompts[1], "again");
    }

    #[test]
    fn with_history_off_a_new_session_in_a_quoted_chat_still_reads_the_quote() {
        let home = home_without_history();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let job = runtime
            .prepare_ask(quoted_call(home.path()))
            .expect("the chat starts");
        let chat = job.chat().expect("a started ask names its chat");
        replied(run(&runtime, &events, 1, job));

        named_turn(&runtime, &events, 2, &chat, home.path(), false);
        named_turn(&runtime, &events, 3, &chat, home.path(), true);

        let prompts = log.lock().expect("the log is not poisoned").prompts.clone();
        assert_eq!(
            prompts[1], "again",
            "the resumed session read the quote already"
        );
        assert_eq!(
            prompts[2],
            "<quote>\nLaunch notes\nShip Friday.\n</quote>\n\nagain"
        );
    }

    #[test]
    fn a_new_session_in_a_quoted_chat_reads_the_quote_and_a_resumed_one_does_not() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let job = runtime
            .prepare_ask(quoted_call(home.path()))
            .expect("the chat starts");
        let chat = job.chat().expect("a started ask names its chat");
        replied(run(&runtime, &events, 1, job));

        named_turn(&runtime, &events, 2, &chat, home.path(), false);
        named_turn(&runtime, &events, 3, &chat, home.path(), true);

        let prompts = log.lock().expect("the log is not poisoned").prompts.clone();
        assert_eq!(
            prompts[1], "again",
            "the resumed session read the quote already"
        );
        assert_eq!(
            prompts[2],
            "<quote>\nLaunch notes\nShip Friday.\n</quote>\n\nagain"
        );
    }

    #[test]
    fn with_history_off_neither_a_reply_nor_a_failure_is_saved() {
        let home = home_without_history();
        let (replying, events) = replying_runtime(home.path());
        let ChatStageKind::Replied(reply) =
            run(&replying, &events, 1, request("hi", home.path(), false))
        else {
            panic!("the ask replies");
        };
        assert!(chats(&replying).is_empty());
        assert_eq!(reply.history_entry_id, None);

        let home = home_without_history();
        let (failing, events) = failing_runtime(home.path());
        let kind = run(&failing, &events, 1, request("hi", home.path(), false));
        assert!(matches!(
            kind,
            ChatStageKind::Failed {
                history_entry_id: None,
                ..
            }
        ));
        assert!(chats(&failing).is_empty());
    }

    #[test]
    fn an_ask_that_fails_keeps_its_question_in_its_chat_without_the_providers_words() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, events) = failing_runtime(home.path());

        let kind = run(&runtime, &events, 1, named("When?", "first", home.path()));

        let ChatStageKind::Failed {
            code,
            history_entry_id,
            ..
        } = kind
        else {
            panic!("unexpected {kind:?}");
        };
        let saved = chats(&runtime);
        let [saved] = saved.as_slice() else {
            panic!("one chat, got {}", saved.len());
        };
        assert_eq!(history_entry_id, Some(saved.id));
        assert_eq!(saved.text, "When?");
        assert_eq!(
            saved.content,
            HistoryContent::Ask {
                reply: None,
                chat: Some(named_key("first")),
            }
        );
        assert_eq!(saved.error, Some(RpcFailure::new(code, code.words())));
    }

    fn prompt_file(home: &Path, text: &str) -> PathBuf {
        let file = home.join("polish.md");
        std::fs::write(&file, text).expect("the prompt file");
        file
    }

    fn now_ms() -> u64 {
        elapsed_ms((SystemTime::now(), Instant::now())).0
    }

    fn saved_entry(runtime: &ChatRuntime, home: &Path, reply: &str) -> u64 {
        let saved = runtime.history.save_ask(NewAsk {
            slot: None,
            request: "When?",
            quote: None,
            transcript: None,
            reply: Some(reply),
            workdir: home,
            resume: None,
            chat: None,
            created_at_ms: now_ms(),
            duration_ms: 0,
            failure: None,
        });
        saved.expect("the ask is saved")
    }

    /// Stores `file` as the prompt `name` and admits a run of it on `entry`.
    fn entry_job(
        runtime: &ChatRuntime,
        entry: u64,
        name: &str,
        file: PathBuf,
    ) -> Result<PromptJob, ChatError> {
        use aria_settings::{Prompt, PromptId, Prompts, SettingsPatch};

        let prompt = Prompt::new(
            PromptId::new("polish").expect("id"),
            name.to_owned(),
            PromptKind::Rewrite,
            file,
            true,
            None,
        )
        .expect("prompt");
        runtime
            .settings
            .modify(SettingsPatch {
                prompts: Some(Prompts::new(vec![prompt]).expect("prompts")),
                ..SettingsPatch::default()
            })
            .expect("stored");
        runtime.prepare_prompt(PromptCall {
            input: PromptInput::Entry(entry),
            prompt: PromptChoice::Stored(PromptId::new("polish").expect("id")),
            application: None,
            tap_cancels: false,
            escape_cancels: false,
            output_mode: None,
        })
    }

    fn run_on(
        runtime: &ChatRuntime,
        assistant: &impl Assistant,
        entry: u64,
        file: PathBuf,
    ) -> Result<ChatStageKind, ChatError> {
        let job = entry_job(runtime, entry, "Polish", file)?;
        runtime.run_prompt(
            assistant,
            &job,
            runtime.enabled_records().expect("settings").history,
            &JobControl::never(),
        )
    }

    #[test]
    fn a_prompt_run_on_an_entry_reads_its_reply_and_saves_the_result_under_it() {
        let home = home_with_memory();
        let file = prompt_file(home.path(), "Fix grammar.");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));
        let entry = saved_entry(&runtime, home.path(), "Friday at noon.");

        let job = entry_job(&runtime, entry, "Polish", file).expect("the run is admitted");
        assert_eq!(
            (job.request.name.as_str(), job.request.text.as_str()),
            ("Polish", "Friday at noon.")
        );
        runtime
            .run_prompt(
                &FakeAssistant(Arc::clone(&log)),
                &job,
                runtime.enabled_records().expect("settings").history,
                &JobControl::never(),
            )
            .expect("the run replies");

        assert!(log.lock().unwrap().prompts[0].contains("Friday at noon."));
        let results = runtime.history.results(entry).expect("results list");
        let [result] = results.as_slice() else {
            panic!("one result, got {}", results.len());
        };
        assert_eq!(
            (result.prompt_name.as_str(), result.text.as_str()),
            ("Polish", "Polished.")
        );
    }

    #[test]
    fn a_prompt_on_a_deleted_entry_sends_nothing_and_keeps_nothing() {
        let home = home_with_memory();
        let file = prompt_file(home.path(), "Fix grammar.");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));
        let history = runtime.enabled_records().expect("settings").history;
        let store = runtime.history.storage().expect("history opens");
        let run = |job: &PromptJob| {
            let assistant = FakeAssistant(Arc::clone(&log));
            runtime.run_prompt(&assistant, job, history, &JobControl::never())
        };

        let waiting = saved_entry(&runtime, home.path(), "Friday at noon.");
        let job = entry_job(&runtime, waiting, "Polish", file.clone()).expect("admitted");
        store.delete(waiting).expect("the entry goes");
        assert!(matches!(
            run(&job),
            Err(ChatError::History(HistoryError::Missing))
        ));
        assert!(log.lock().unwrap().prompts.is_empty());

        let running = saved_entry(&runtime, home.path(), "Friday at noon.");
        let job = entry_job(&runtime, running, "Polish", file).expect("admitted");
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            store.delete(running).expect("the entry goes");
        }));
        run(&job).expect("whoever asked still gets the reply");
        assert!(runtime.history.results(running).is_err());
    }

    #[test]
    fn the_built_in_note_names_the_person_as_the_transcript_does() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();
        let config =
            SpeakerConfig::load(&aria_settings::SettingsFile::default().speaker, home.path());
        let store = ProfileStore::open(config.profiles_dir.clone());
        for (name, role) in [("sam", Role::Owner), ("ana", Role::Guest)] {
            let mut voice = aria_kit::speaker::enrolled_voice(name, role, vec![1.0; 256]);
            voice.engine = aria_speaker::wespeaker::NAME.to_owned();
            store.save(&voice, Replace::Never).unwrap();
        }
        let names: Vec<String> = enrolled_at_microphone(&config)
            .into_iter()
            .map(|profile| {
                let name = profile.name.to_string();
                match name.split_once(" (") {
                    Some((_, place)) => place.trim_end_matches(')').to_owned(),
                    None => name,
                }
            })
            .collect();

        assert_eq!(names.len(), 2);
        for name in names {
            assert!(BUILT_IN_NOTE.contains(&format!("“{name}”")), "{name}");
        }
    }

    #[test]
    fn a_note_on_an_entry_that_is_no_transcript_gives_it_no_title() {
        let home = home_with_memory();
        let log = Arc::new(Mutex::new(Log {
            title: Some("Lunch".to_owned()),
            ..Log::default()
        }));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));
        let entry = saved_entry(&runtime, home.path(), "Friday at noon.");
        let job = runtime
            .prepare_prompt(PromptCall {
                input: PromptInput::Entry(entry),
                prompt: PromptChoice::BuiltInNote,
                application: None,
                tap_cancels: false,
                escape_cancels: false,
                output_mode: None,
            })
            .expect("the run is admitted");
        runtime
            .run_prompt(
                &FakeAssistant(Arc::clone(&log)),
                &job,
                runtime.enabled_records().expect("settings").history,
                &JobControl::never(),
            )
            .expect("the run replies");

        assert_eq!(log.lock().unwrap().shapes, [AnswerShape::TitledText]);
        assert_eq!(runtime.history.results(entry).unwrap().len(), 1);
        assert_eq!(runtime.history.get(entry).unwrap().title, None);
    }

    #[test]
    fn a_one_off_prompt_runs_its_own_instructions_as_compose_and_saves_under_its_first_line() {
        let home = home_with_memory();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&log));
        let entry = saved_entry(&runtime, home.path(), "Friday at noon.");

        // No prompt is stored: a one-off needs none.
        let job = runtime
            .prepare_prompt(PromptCall {
                input: PromptInput::Entry(entry),
                prompt: PromptChoice::OneOff(
                    Instructions::new("\n  List the action items. \nKeep it short.".into())
                        .unwrap(),
                ),
                application: None,
                tap_cancels: false,
                escape_cancels: false,
                output_mode: None,
            })
            .expect("the run is admitted");
        assert_eq!(
            (job.request.name.as_str(), job.request.kind),
            ("List the action items.", PromptKind::Compose)
        );
        runtime
            .run_prompt(
                &FakeAssistant(Arc::clone(&log)),
                &job,
                runtime.enabled_records().expect("settings").history,
                &JobControl::never(),
            )
            .expect("the run replies");

        let prompt = log.lock().unwrap().prompts.pop().expect("one prompt run");
        assert!(prompt.starts_with("\n  List the action items. \nKeep it short."));
        let results = runtime.history.results(entry).expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].prompt_name, "List the action items.");
    }

    #[test]
    fn a_prompt_cannot_run_on_a_blank_entry() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let entry = saved_entry(&runtime, home.path(), " \n");

        let error = entry_job(&runtime, entry, "Polish", home.path().join("polish.md"))
            .expect_err("the entry has no text");

        assert!(matches!(
            error,
            ChatError::History(HistoryError::EntryEmpty)
        ));
        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::HistoryEntryEmpty);
    }

    fn begun_transcript(runtime: &ChatRuntime, home: &Path) -> (u64, PathBuf) {
        let store = runtime.history.storage().expect("history opens");
        let (sink, kept) = aria_voice::system_transcription::TranscriptFolders::at(home)
            .start(
                None,
                Some(store),
                aria_voice::system_transcription::SaveHistory::On,
            )
            .expect("the session begins");
        drop(sink);
        match kept {
            aria_voice::system_transcription::Kept::History { path, id } => (id, path),
            _ => panic!("history names the session"),
        }
    }

    fn quoting(workdir: &Path, entry: u64, text: &str) -> AskCall {
        AskCall {
            chat: ChatChoice::Start {
                workdir: workdir.to_path_buf(),
                quote: Some(Quoted {
                    text: Quote::new(text.to_owned()).expect("a valid quote"),
                    entry: Some(entry),
                }),
            },
            ..call("make it shorter", workdir)
        }
    }

    #[test]
    fn a_chat_about_an_entry_that_cannot_be_read_is_refused_and_one_about_no_transcript_starts() {
        let home = tempfile::tempdir().expect("a temp home");
        let (mut runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let store = runtime.history.storage().expect("history opens");
        let entry = saved_entry(&runtime, home.path(), "Ship it Friday.");
        let call = || quoting(home.path(), entry, "Ship it Friday.");

        let chat = runtime.prepare_ask(call()).expect("it starts").chat();
        let about = runtime
            .records
            .about(&chat.expect("it has a name"))
            .unwrap();
        assert_eq!(about.expect("it is held").transcript, None);

        store.delete(entry).expect("the entry goes");
        let refused = runtime.prepare_ask(call()).expect_err("the entry is gone");
        assert_eq!(RpcErrorCode::from(&refused), RpcErrorCode::HistoryMissing);

        runtime.history = Arc::new(HistoryStore::new());
        let refused = runtime.prepare_ask(call()).expect_err("nothing opens");
        assert_eq!(
            RpcErrorCode::from(&refused),
            RpcErrorCode::HistoryUnavailable
        );
    }

    #[test]
    fn a_chat_nobody_took_leaves_no_record() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));

        let job = runtime
            .prepare_ask_with(quoted_call(home.path()), &CancelToken::never())
            .expect("the chat starts");
        let chat = job.chat().expect("a started ask names its chat");
        assert!(runtime.records.knows_for_tests(&chat));
        drop(job);

        assert!(!runtime.records.knows_for_tests(&chat));
        assert!(runtime.records.about(&chat).unwrap().is_none());
    }

    #[test]
    fn a_chat_never_starts_from_words_an_erasure_took_out() {
        use aria_voice::system_transcription::sessions::SessionEnd;
        use aria_voice::system_transcription::{SaveHistory, TranscriptSaving};

        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let store = runtime.history.storage().expect("history opens");
        let (entry, transcript) = begun_transcript(&runtime, home.path());
        let before = "[00:00:00] Speaker 1: Hi.\n\n[00:00:01] You: Secret.\n";
        std::fs::write(&transcript, before).expect("the transcript");
        runtime.history.finish_transcript(entry, 1_000, None);
        let start = |text: &str| {
            runtime
                .prepare_ask(quoting(home.path(), entry, text))
                .map(drop)
                .map_err(|error| RpcErrorCode::from(&error))
        };
        assert_eq!(start(before), Ok(()));
        let renamed = "[00:00:00] Ana: Hi.\n";
        assert_eq!(start(renamed), Ok(()), "a name can change under a page");

        let notes = runtime.call_notes();
        let folder = notes.folder().expect("sessions open");
        let settings = aria_settings::Settings::default();
        let mut recorded = folder
            .begin(
                &transcript,
                TranscriptSaving::History,
                settings.transcription_audio_retention,
                &settings.transcription_language,
            )
            .expect("the session begins");
        recorded.set_history(Arc::clone(&store));
        folder
            .erase_yours(recorded.id(), 0..u64::MAX, &store, SaveHistory::On)
            .expect("it is noted");
        recorded.end(SessionEnd::CutShort);
        let left = store.get(entry).expect("the entry stays").text;
        assert_eq!(left, "[00:00:00] Speaker 1: Hi.\n");

        assert_eq!(start(before), Err(RpcErrorCode::HistoryMissing));
        assert_eq!(start(&left), Ok(()));
        assert_eq!(start(left.trim()), Ok(()));
        assert_eq!(start("They say hi."), Err(RpcErrorCode::HistoryMissing));
        store
            .save_result(store.mark(entry), "Polish", "They say hi.", now_ms())
            .expect("the result is saved");
        assert_eq!(start("They say hi."), Ok(()));

        // More than an entry shows.
        let long = format!("{left}\n{}", "[00:00:02] Ana: Hm.\n\n".repeat(60_000));
        std::fs::write(&transcript, long + "[23:00:00] Ana: Bye.\n").expect("the transcript");
        assert_eq!(start("[23:00:00] Ana: Bye."), Ok(()));
    }

    #[test]
    fn a_chat_whose_transcript_is_deleted_answers_no_more_and_keeps_no_late_reply() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let store = runtime.history.storage().expect("history opens");
        let asked = || {
            let (entry, transcript) = begun_transcript(&runtime, home.path());
            std::fs::write(transcript, "[00:00:01] Ship it Friday.\n").expect("the transcript");
            runtime.history.finish_transcript(entry, 1_000, None);
            let mut call = quoted_call(home.path());
            if let ChatChoice::Start {
                quote: Some(quote), ..
            } = &mut call.chat
            {
                quote.entry = Some(entry);
            }
            (entry, runtime.prepare_ask(call).expect("the chat starts"))
        };

        let (entry, job) = asked();
        assert!(store.delete(entry).expect("the transcript is deleted"));
        let outcome = run(&runtime, &events, 1, job);
        assert!(
            matches!(
                outcome,
                ChatStageKind::Failed {
                    code: RpcErrorCode::HistoryMissing,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert!(log.lock().unwrap().prompts.is_empty(), "nothing was sent");

        let (entry, job) = asked();
        let chat = job.chat().expect("a started ask names its chat");
        let key = SessionKey::named(&chat);
        let deleting = Arc::clone(&store);
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            assert!(deleting.delete(entry).expect("the transcript is deleted"));
        }));
        replied(run(&runtime, &events, 2, job));
        assert_eq!(chats(&runtime).len(), 0);
        let session = runtime.records.sessions.recall(&key).expect("records");
        assert_eq!(session, None, "nothing continues the deleted chat");

        runtime.records.forget_outdated(&store).expect("records");
        let follow_up = named_call(&chat.name, Some(home.path()));
        let job = runtime.prepare_ask(follow_up).expect("it is taken");
        let outcome = run(&runtime, &events, 3, job);
        assert!(matches!(outcome, ChatStageKind::Failed { .. }));
        assert_eq!(chats(&runtime).len(), 0, "its name quotes the transcript");
        let folder_of = || runtime.records.folders.recall(&key).expect("records");
        assert_eq!(folder_of(), None);

        // The transcript went after the ask looked, and before it had a folder.
        let folder = runtime
            .records
            .start_in(key.clone(), home.path(), &About::default());
        folder.expect("records");
        let follow_up = named_call(&chat.name, None);
        let job = runtime.prepare_ask(follow_up).expect("it is taken");
        let outcome = run(&runtime, &events, 4, job);
        assert!(matches!(outcome, ChatStageKind::Failed { .. }));
        assert_eq!(folder_of(), None);
    }

    const SAID: &str = "[00:00:01] Ship it Friday.\n";

    fn ended_transcript(runtime: &ChatRuntime, home: &Path, text: &str) -> (u64, PathBuf) {
        let (entry, path) = begun_transcript(runtime, home);
        std::fs::write(&path, text).expect("the transcript");
        runtime.history.finish_transcript(entry, 1_000, None);
        (entry, path)
    }

    fn save_history(runtime: &ChatRuntime, is_on: bool) {
        let patch = aria_settings::SettingsPatch {
            history_enabled: Some(is_on),
            ..Default::default()
        };
        runtime.settings.modify(patch).expect("the settings change");
    }

    fn is_missing(outcome: &ChatStageKind) -> bool {
        matches!(
            outcome,
            ChatStageKind::Failed {
                code: RpcErrorCode::HistoryMissing,
                ..
            }
        )
    }

    #[test]
    fn a_deleted_transcript_ends_the_reply_about_it() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log {
            waits_for_cancel: true,
            ..Log::default()
        }));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let (entry, _) = ended_transcript(&runtime, home.path(), SAID);
        let job = runtime.prepare_ask(quoting(home.path(), entry, SAID));
        let job = job.expect("the chat starts");
        let chat = job.chat().expect("it has a name");
        let store = runtime.history.storage().expect("history opens");
        let records = Arc::clone(&runtime.records);
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            store.delete(entry).expect("the transcript is deleted");
            records.forget_outdated(&store).expect("records");
        }));

        let outcome = run(&runtime, &events, 1, job);

        assert!(is_missing(&outcome), "{outcome:?}");
        assert!(log.lock().unwrap().prompts.is_empty(), "it ran on");
        assert!(chats(&runtime).is_empty());
        assert!(!runtime.records.knows_for_tests(&chat));
    }

    #[test]
    fn a_waiting_question_cannot_follow_a_reused_name_to_another_transcript() {
        let home = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log {
            waits_for_cancel: true,
            ..Log::default()
        }));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let (old, _) = ended_transcript(&runtime, home.path(), SAID);
        let (new, _) = ended_transcript(&runtime, home.path(), SAID);
        let first = runtime
            .prepare_ask(quoting(home.path(), old, SAID))
            .unwrap();
        let chat = first.chat().unwrap();
        let waiting = runtime.prepare_ask(named_call(&chat.name, None)).unwrap();
        let cancelled = runtime
            .prepare_ask(named_call(&chat.name, Some(home.path())))
            .unwrap();
        let store = runtime.history.storage().unwrap();
        let records = Arc::clone(&runtime.records);
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            store.delete(old).unwrap();
            records.forget_outdated(&store).unwrap();
        }));
        assert!(is_missing(&run(&runtime, &events, 1, first)));
        log.lock().unwrap().waits_for_cancel = false;

        let start = || {
            runtime
                .prepare_ask(quoting(home.path(), new, SAID))
                .unwrap()
        };
        let other = start();
        assert_eq!(runtime.save_unstarted(cancelled, None), None);
        assert!(is_missing(&run(&runtime, &events, 2, waiting)));
        assert!(log.lock().unwrap().prompts.is_empty());
        assert!(chats(&runtime).is_empty());
        replied(run(&runtime, &events, 3, other));
        assert_eq!(start().chat(), Some(chat), "the lane gave its name back");
    }

    #[test]
    fn a_chat_goes_with_its_transcript_whatever_history_kept_of_it() {
        for loss in [
            "history was off",
            "its asks are gone",
            "its record is damaged",
        ] {
            let home = tempfile::tempdir().expect("a temp home");
            let log = Arc::new(Mutex::new(Log::default()));
            let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
            let (entry, _) = ended_transcript(&runtime, home.path(), SAID);
            save_history(&runtime, loss != "history was off");
            let job = runtime.prepare_ask(quoting(home.path(), entry, SAID));
            let job = job.expect("the chat starts");
            let chat = job.chat().expect("it has a name");
            replied(run(&runtime, &events, 1, job));
            save_history(&runtime, true);
            match loss {
                "its asks are gone" => {
                    let store = runtime.history.storage().expect("history opens");
                    let section = aria_voice::history::HistorySection::Chat;
                    store.clear(Some(section)).expect("it clears");
                }
                "its record is damaged" => {
                    std::fs::write(home.path().join(CHAT_FOLDERS_FILE), "damaged").unwrap();
                }
                _ => {}
            }
            drop((runtime, events));

            let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
            let follow_up = || {
                let call = named_call(&chat.name, Some(home.path()));
                runtime.prepare_ask(call).expect("it is taken")
            };
            replied(run(&runtime, &events, 2, follow_up()));
            assert_eq!(
                chats(&runtime).len(),
                if loss == "its record is damaged" {
                    2
                } else {
                    1
                }
            );
            let store = runtime.history.storage().expect("history opens");
            store.delete(entry).expect("the transcript is deleted");
            runtime.records.forget_outdated(&store).expect("records");

            assert!(chats(&runtime).is_empty(), "{loss}");
            assert!(!runtime.records.knows_for_tests(&chat), "{loss}");
            let outcome = run(&runtime, &events, 3, follow_up());
            assert!(is_missing(&outcome), "{loss}: {outcome:?}");
        }
    }

    #[test]
    fn a_chat_about_a_reply_on_a_transcript_goes_with_the_transcript() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let (entry, _) = ended_transcript(&runtime, home.path(), SAID);
        let ask = |ticket, entry, text| {
            let job = runtime.prepare_ask(quoting(home.path(), entry, text));
            let job = job.expect("the chat starts");
            let chat = job.chat().expect("it has a name");
            replied(run(&runtime, &events, ticket, job));
            chat
        };
        ask(1, entry, SAID);
        let store = runtime.history.storage().expect("history opens");
        let reply = chats(&runtime)[0].id;
        store
            .save_result(store.mark(reply), "Polish", "They ship Friday.", now_ms())
            .expect("the result is saved");
        let second = ask(2, reply, "They ship Friday.");

        store.delete(entry).expect("the transcript is deleted");
        runtime.records.forget_outdated(&store).expect("records");

        assert!(chats(&runtime).is_empty());
        assert!(!runtime.records.knows_for_tests(&second));
    }

    #[test]
    fn a_chat_about_a_whole_transcript_reads_each_new_text_once() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let (entry, path) = ended_transcript(&runtime, home.path(), SAID);
        // As the app shows it.
        let job = runtime.prepare_ask(quoting(home.path(), entry, SAID.trim()));
        let job = job.expect("the chat starts");
        let chat = job.chat().expect("it has a name");
        replied(run(&runtime, &events, 1, job));
        let part = runtime.prepare_ask(quoting(home.path(), entry, "Friday"));
        let part = part.expect("the chat starts");
        let about_part = part.chat().expect("it has a name");
        replied(run(&runtime, &events, 2, part));
        named_turn(&runtime, &events, 3, &chat, home.path(), false);
        let now = "[00:00:01] Omar: No, Monday.\n";
        std::fs::write(&path, now).expect("the transcript");

        log.lock().unwrap().failures = 1;
        let failed = runtime.prepare_ask(named_call(&chat.name, None));
        run(&runtime, &events, 4, failed.expect("it is taken"));
        named_turn(&runtime, &events, 5, &chat, home.path(), false);
        drop((runtime, events));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        named_turn(&runtime, &events, 6, &chat, home.path(), false);
        named_turn(&runtime, &events, 7, &about_part, home.path(), false);
        named_turn(&runtime, &events, 8, &chat, home.path(), true);

        let prompts = log.lock().unwrap().prompts.clone();
        let quoted = format!("<quote>\n{now}\n</quote>\n\nagain");
        assert_eq!(prompts[2], "again", "it read that text already");
        assert!(prompts[3].contains("Monday"));
        assert_eq!(prompts[4], quoted, "the turn before failed");
        assert_eq!(prompts[5], "again", "once is enough, also after a restart");
        assert_eq!(prompts[6], "again", "it is about what the person chose");
        assert_eq!(prompts[7], quoted);
        let saved = runtime.history.chat_quote(&chat).expect("history reads");
        assert_eq!(saved.expect("it has a quote").as_str(), now);
    }

    #[test]
    fn a_chat_about_a_moved_transcript_goes_on_with_what_it_read() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let (entry, path) = ended_transcript(&runtime, home.path(), SAID);
        let job = runtime.prepare_ask(quoting(home.path(), entry, SAID));
        let job = job.expect("the chat starts");
        let chat = job.chat().expect("it has a name");
        replied(run(&runtime, &events, 1, job));
        std::fs::remove_file(&path).expect("the transcript goes");
        let restorable = std::collections::HashSet::from([path]);
        let swept = runtime.history.maintenance(Some(&restorable));
        swept.expect("it sweeps");
        drop((runtime, events));

        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        named_turn(&runtime, &events, 2, &chat, home.path(), false);
        named_turn(&runtime, &events, 3, &chat, home.path(), true);

        let prompts = log.lock().unwrap().prompts.clone();
        assert_eq!(prompts[1], "again");
        assert!(prompts[2].contains("Ship it Friday."), "{}", prompts[2]);
    }

    #[test]
    fn a_chat_whose_asks_expired_leaves_no_words_and_still_goes_with_its_transcript() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let (entry, _) = ended_transcript(&runtime, home.path(), SAID);
        let ask = |ticket, call| {
            let job = runtime.prepare_ask(call).expect("it is taken");
            let chat = job.chat().expect("it has a name");
            replied(run(&runtime, &events, ticket, job));
            chat
        };
        let chat = ask(1, quoting(home.path(), entry, SAID));
        save_history(&runtime, false);
        let unsaved = ask(2, quoting(home.path(), entry, "Friday"));
        save_history(&runtime, true);
        let store = runtime.history.storage().expect("history opens");
        // Leaves what the expiry of every ask leaves.
        let section = aria_voice::history::HistorySection::Chat;
        store.clear(Some(section)).expect("it clears");

        assert!(runtime.records.forget_expired(&store).expect("records"));

        assert!(!runtime.records.forget_expired(&store).expect("records"));
        for file in [CHAT_FOLDERS_FILE, SESSION_FILE] {
            let kept = std::fs::read_to_string(home.path().join(file)).expect("it is there");
            assert!(!kept.contains("Ship"), "{kept}");
        }
        assert!(
            runtime.records.knows_for_tests(&unsaved),
            "it never expired"
        );
        // A page can still be open on it.
        ask(3, named_call(&chat.name, Some(home.path())));
        let prompts = log.lock().unwrap().prompts.clone();
        assert!(prompts[2].contains("Ship it Friday."), "it knows the call");
        store.delete(entry).expect("the transcript is deleted");
        assert!(chats(&runtime).is_empty());
    }

    #[test]
    fn chats_are_cleared_only_while_none_replies_and_leave_nothing_behind() {
        use aria_voice::history::HistorySection;
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let source = saved_entry(&runtime, home.path(), "Ship it Friday.");
        let job = runtime.prepare_ask(quoting(home.path(), source, "Ship it Friday."));
        let job = job.expect("the chat starts");
        let chat = job.chat().expect("it has a name");
        replied(run(&runtime, &events, 1, job));
        let sessions = runtime.sessions();
        let clearing = Arc::clone(&sessions);
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            for section in [None, Some(HistorySection::Chat)] {
                assert!(matches!(clearing.clear(section), Err(HistoryError::Busy)));
            }
            let other = clearing.clear(Some(HistorySection::SystemTranscription));
            other.expect("it touches no chat");
        }));
        named_turn(&runtime, &events, 2, &chat, home.path(), false);
        assert_eq!(chats(&runtime).len(), 3, "nothing was deleted");

        sessions.clear(None).expect("nobody replies");

        assert!(chats(&runtime).is_empty());
        assert!(
            !runtime.records.knows_for_tests(&chat),
            "its quote went too"
        );
    }

    #[test]
    fn a_chat_that_is_replying_never_expires() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let chat = start(&runtime, home.path());
        named_turn(&runtime, &events, 1, &chat, home.path(), false);
        let store = runtime.history.storage().expect("history opens");
        let records = Arc::clone(&runtime.records);
        log.lock().unwrap().meanwhile = Some(Box::new(move || {
            let section = aria_voice::history::HistorySection::Chat;
            store.clear(Some(section)).expect("it clears");
            assert!(!records.forget_expired(&store).expect("records"));
        }));

        named_turn(&runtime, &events, 2, &chat, home.path(), false);

        assert_eq!(chats(&runtime).len(), 1);
        assert!(runtime.records.knows_for_tests(&chat));
    }

    #[test]
    fn a_bad_transcript_id_does_not_keep_an_earlier_outdated_chat_on_disk() {
        let home = tempfile::tempdir().unwrap();
        let (runtime, _events) = replying_runtime(home.path());
        let store = runtime.history.storage().unwrap();
        let (old, _) = ended_transcript(&runtime, home.path(), SAID);
        let start = |name, mark| {
            runtime
                .records
                .start_for_tests(name, home.path(), Some(mark))
        };
        let outdated = start("outdated", store.mark(old));
        let bad = start("bad", TextMark::new(u64::MAX, 0));
        let later = start("later", store.mark(old));
        store.delete(old).unwrap();

        assert!(matches!(
            runtime.records.forget_outdated(&store),
            Err(OutdatedError::History(HistoryError::InvalidRequest))
        ));

        let records = ChatRecords::open(&home.path().join("settings.toml"));
        assert!(!records.knows_for_tests(&outdated));
        for chat in [bad, later] {
            let key = SessionKey::named(&chat);
            assert_eq!(
                records.sessions.recall(&key).unwrap().as_deref(),
                Some("resume")
            );
            assert_eq!(
                records.folders.recall(&key).unwrap().as_deref(),
                Some(home.path())
            );
        }
    }

    #[test]
    fn a_sweep_after_restart_forgets_only_outdated_then_expired_chats() {
        let home = tempfile::tempdir().unwrap();
        let (runtime, _events) = replying_runtime(home.path());
        let store = runtime.history.storage().unwrap();
        let (old, _) = ended_transcript(&runtime, home.path(), SAID);
        let (live, _) = ended_transcript(&runtime, home.path(), SAID);
        let start = |name, entry, saved| {
            let chat = runtime.records.start_for_tests(name, home.path(), entry);
            if saved {
                runtime
                    .records
                    .folders
                    .mark_saved(&SessionKey::named(&chat))
                    .unwrap();
            }
            chat
        };
        let before = store.mark(old);
        let current = store.mark(live);
        let outdated = [
            start("one", Some(before), true),
            start("two", Some(before), false),
        ];
        let expired = start("three", Some(current), true);
        let plain = start("four", None, true);
        let kept = start("five", Some(current), false);
        runtime
            .records
            .folders
            .mark_read(&SessionKey::named(&expired), "read")
            .unwrap();
        store.delete(old).unwrap();

        let records = ChatRecords::open(&home.path().join("settings.toml"));
        records.forget_outdated(&store).unwrap();
        for chat in &outdated {
            assert!(!records.knows_for_tests(chat));
            assert_eq!(
                records.about(chat).unwrap().unwrap().transcript,
                Some(before)
            );
        }
        assert!(records.knows_for_tests(&expired));
        assert!(records.knows_for_tests(&plain));
        assert!(records.forget_expired(&store).unwrap());
        assert!(!records.forget_expired(&store).unwrap());
        assert!(!records.knows_for_tests(&expired));
        assert!(!records.knows_for_tests(&plain));
        assert!(records.about(&plain).unwrap().is_none());
        let left = records.about(&expired).unwrap().unwrap();
        assert_eq!(left.transcript, Some(current));
        assert_eq!(left.read.as_deref(), Some("read"));
        let key = SessionKey::named(&kept);
        assert_eq!(
            records.sessions.recall(&key).unwrap().as_deref(),
            Some("resume")
        );
        assert_eq!(
            records.folders.recall(&key).unwrap().as_deref(),
            Some(home.path())
        );
    }

    #[test]
    fn a_prompt_runs_only_on_a_mac_audio_transcript_read_whole() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let (id, transcript) = begun_transcript(&runtime, home.path());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .and_then(|mut file| {
                std::io::Write::write_all(&mut file, b"[00:00:01] Ship it Friday.")
            })
            .expect("the transcript");
        runtime.history.finish_transcript(id, 1_000, None);
        let entry = runtime
            .history
            .list(aria_voice::history::HistoryQuery {
                section: Some(aria_voice::history::HistorySection::SystemTranscription),
                query: String::new(),
                before_id: None,
                limit: 1,
                collapse_chats: false,
            })
            .expect("history lists")
            .entries[0]
            .id;
        let file = home.path().join("polish.md");
        assert_eq!(
            entry_job(&runtime, entry, "Polish", file.clone())
                .expect("the whole transcript is read")
                .request
                .text,
            "[00:00:01] Ship it Friday."
        );

        std::fs::remove_dir_all(transcript.parent().expect("the transcript's folder"))
            .expect("the transcript's folder goes");
        let error =
            entry_job(&runtime, entry, "Polish", file).expect_err("only the excerpt is left");

        assert!(matches!(
            error,
            ChatError::History(HistoryError::TranscriptUnreadable)
        ));
        assert_eq!(
            RpcErrorCode::from(&error),
            RpcErrorCode::HistoryTranscriptUnreadable
        );
    }

    #[test]
    fn a_prompt_run_with_history_off_or_that_failed_saves_no_result() {
        let home = home_without_history();
        let file = prompt_file(home.path(), "Fix grammar.");
        let log = Arc::new(Mutex::new(Log::default()));
        let (off, _events) = runtime_with(home.path(), logging_assistants(&log));
        let entry = saved_entry(&off, home.path(), "Friday at noon.");
        run_on(&off, &FakeAssistant(log), entry, file).expect("the run replies");
        assert!(off.history.results(entry).expect("results list").is_empty());

        let home = tempfile::tempdir().expect("a temp home");
        prompt_file(home.path(), "Fix grammar.");
        let (failing, _events) = failing_runtime(home.path());
        let entry = saved_entry(&failing, home.path(), "Friday at noon.");
        let failed = FailingAssistant { signed_out: false };
        assert!(run_on(&failing, &failed, entry, home.path().join("polish.md")).is_err());
        assert!(
            failing
                .history
                .results(entry)
                .expect("results list")
                .is_empty()
        );
    }

    #[test]
    fn a_prompt_cannot_run_on_a_missing_entry() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));

        assert!(matches!(
            entry_job(&runtime, 99, "Polish", home.path().join("polish.md")),
            Err(ChatError::History(HistoryError::Missing))
        ));
    }

    #[test]
    fn a_failed_turn_is_not_kept() {
        let home = home_with_memory();
        enroll_owner(home.path());
        let (runtime, events) = failing_runtime(home.path());
        let heard = ChatRequest {
            own_voice: true,
            ..request("hello", home.path(), false)
        };

        let kind = run(&runtime, &events, 1, heard.clone());

        assert!(matches!(kind, ChatStageKind::Failed { .. }));
        assert!(turns(home.path(), &heard).is_empty());
    }

    #[test]
    fn a_server_error_for_a_model_the_server_lacks_says_to_load_it() {
        let error = diagnose(
            &ServerWithout("qwen"),
            AssistantId::LocalModel,
            AssistantError::Provider(ProviderError::HttpStatus),
            &CancelToken::never(),
        )
        .error;

        assert!(
            matches!(&error, AssistantError::ModelMissing { model } if model == "qwen"),
            "{error:?}"
        );
        assert_eq!(
            RpcErrorCode::from(&ChatError::Assistant(error)),
            RpcErrorCode::AssistantUnavailable
        );
    }

    /// A model server that answers but doesn't list its one model.
    struct ServerWithout(&'static str);

    impl Assistant for ServerWithout {
        type Session = FailingSession;

        fn sign_in(
            &self,
            _method: SignInMethod,
            _cancel: &CancelToken,
            _progress: &mut dyn FnMut(SignInProgress),
        ) -> Result<(), SignInError> {
            Err(SignInError::Unsupported)
        }

        fn models(&self, _cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError> {
            Ok(Vec::new())
        }

        fn check_ready(&self, _cancel: &CancelToken) -> AssistantStatus {
            AssistantStatus::ModelMissing {
                model: self.0.to_owned(),
            }
        }

        fn open(&self, _spec: SessionSpec<'_>) -> Self::Session {
            FailingSession
        }

        fn run_prompt(
            &self,
            _request: &PromptRun<'_>,
            _cancel: &CancelToken,
            _timeout: Duration,
        ) -> Result<PromptAnswer, AssistantError> {
            Err(AssistantError::Provider(ProviderError::HttpStatus))
        }
    }

    pub(in crate::daemon) struct FailingAssistant {
        pub(in crate::daemon) signed_out: bool,
    }

    impl Assistant for FailingAssistant {
        type Session = FailingSession;

        fn sign_in(
            &self,
            _method: SignInMethod,
            _cancel: &CancelToken,
            _progress: &mut dyn FnMut(SignInProgress),
        ) -> Result<(), SignInError> {
            Err(SignInError::Unsupported)
        }

        fn models(&self, _cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError> {
            Err(AssistantError::Failed("down".to_owned()))
        }

        fn check_ready(&self, _cancel: &CancelToken) -> AssistantStatus {
            if self.signed_out {
                AssistantStatus::SignedOut { fix: "sign in" }
            } else {
                AssistantStatus::Ready
            }
        }

        fn open(&self, _spec: SessionSpec<'_>) -> Self::Session {
            FailingSession
        }

        fn run_prompt(
            &self,
            _request: &PromptRun<'_>,
            _cancel: &CancelToken,
            _timeout: Duration,
        ) -> Result<PromptAnswer, AssistantError> {
            Err(AssistantError::Failed("down".to_owned()))
        }
    }

    pub(in crate::daemon) struct FailingSession;

    impl Session for FailingSession {
        fn prompt(
            &mut self,
            _text: &str,
            _steps: &mut dyn StepSink,
            _cancel: &CancelToken,
            _timeout: Duration,
        ) -> Result<String, AssistantError> {
            Err(AssistantError::Failed("down".to_owned()))
        }

        fn resume_id(&self) -> Option<&str> {
            None
        }
    }

    pub(in crate::daemon) fn logging_assistants(
        log: &Arc<Mutex<Log>>,
    ) -> impl Fn(AssistantId) -> FakeAssistant + Send + Sync + 'static {
        let log = Arc::clone(log);
        move |_assistant_id| FakeAssistant(Arc::clone(&log))
    }

    impl From<PromptRequest> for PromptJob {
        fn from(request: PromptRequest) -> Self {
            Self {
                request,
                made_from: None,
                provider: None,
                note: None,
            }
        }
    }

    impl From<ChatRequest> for AskJob {
        fn from(request: ChatRequest) -> Self {
            Self {
                slot: None,
                started: None,
                text: request.text,
                guide: None,
                place: Place::Folder {
                    workdir: request.workdir,
                    chat: request.name.map(|name| {
                        Reservation::from(ChatKey {
                            assistant_id: request.assistant_id,
                            name,
                        })
                    }),
                },
                assistant_id: request.assistant_id,
                model_id: request.model_id,
                provider: None,
                new_session: request.new_session,
                output_mode: request.output_mode,
                own_voice: request.own_voice,
                tap_cancels: request.tap_cancels,
            }
        }
    }

    pub(in crate::daemon::chat) fn request(
        text: &str,
        workdir: &Path,
        new_session: bool,
    ) -> ChatRequest {
        ChatRequest {
            text: text.to_owned(),
            workdir: workdir.to_path_buf(),
            assistant_id: AssistantId::ClaudeCode,
            model_id: None,
            name: None,
            new_session,
            output_mode: None,
            own_voice: false,
            tap_cancels: false,
        }
    }

    fn named(text: &str, session: &str, workdir: &Path) -> ChatRequest {
        ChatRequest {
            name: Some(ChatName::new(session).expect("a valid name")),
            ..request(text, workdir, false)
        }
    }

    fn named_key(session: &str) -> ChatKey {
        ChatKey {
            assistant_id: AssistantId::ClaudeCode,
            name: ChatName::new(session).expect("a valid name"),
        }
    }

    fn call(text: &str, workdir: &Path) -> AskCall {
        AskCall {
            text: text.to_owned(),
            chat: ChatChoice::Folder {
                workdir: workdir.to_path_buf(),
                new_session: false,
            },
            assistant_id: AssistantId::ClaudeCode,
            model_id: None,
            output_mode: None,
            own_voice: false,
            tap_cancels: false,
        }
    }

    fn named_call(name: &ChatName, workdir: Option<&Path>) -> AskCall {
        AskCall {
            chat: ChatChoice::Named {
                name: name.clone(),
                workdir: workdir.map(Path::to_path_buf),
                new_session: false,
            },
            ..call("hello", Path::new("/unused"))
        }
    }

    fn start(runtime: &ChatRuntime, workdir: &Path) -> ChatKey {
        runtime
            .prepare_ask(AskCall {
                chat: ChatChoice::Start {
                    workdir: workdir.to_path_buf(),
                    quote: None,
                },
                ..call("hello", workdir)
            })
            .expect("the chat starts")
            .chat()
            .expect("a started ask names its chat")
    }

    fn folder_of(runtime: &ChatRuntime, call: AskCall) -> Result<PathBuf, ChatError> {
        runtime
            .prepare_ask(call)
            .and_then(|job| runtime.resolve(job))
            .map(|request| request.workdir)
    }

    /// A home whose history keeps nothing, so only the record knows a folder.
    fn home_without_history() -> tempfile::TempDir {
        let home = tempfile::tempdir().expect("a temp home");
        std::fs::create_dir_all(home.path().join(".aria")).expect("the settings folder");
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            "[history]\nenabled = false\n",
        )
        .expect("the settings file");
        home
    }

    /// A named ask in `workdir` that replies, so its resume id is recorded.
    fn named_turn(
        runtime: &ChatRuntime,
        events: &std::sync::mpsc::Receiver<ChatStage>,
        ticket: u64,
        chat: &ChatKey,
        workdir: &Path,
        new_session: bool,
    ) -> ChatStageKind {
        run(
            runtime,
            events,
            ticket,
            ChatRequest {
                name: Some(chat.name.clone()),
                ..request("again", workdir, new_session)
            },
        )
    }

    fn replying_runtime(home: &Path) -> (ChatRuntime, std::sync::mpsc::Receiver<ChatStage>) {
        runtime_with(home, logging_assistants(&Arc::default()))
    }

    fn failing_runtime(home: &Path) -> (ChatRuntime, std::sync::mpsc::Receiver<ChatStage>) {
        runtime_with(home, |_assistant_id| FailingAssistant { signed_out: false })
    }

    #[test]
    fn a_follow_up_runs_in_the_recorded_folder_even_when_the_ask_names_another() {
        let home = home_without_history();
        let recorded = home.path().join("recorded");
        let elsewhere = home.path().join("elsewhere");
        std::fs::create_dir(&recorded).expect("a folder");
        std::fs::create_dir(&elsewhere).expect("another folder");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let session = ChatName::new("plans").expect("a valid name");
        folder_of(&runtime, named_call(&session, Some(&recorded))).expect("the first ask");

        let folder = folder_of(&runtime, named_call(&session, Some(&elsewhere)));

        assert_eq!(folder.expect("the follow-up is admitted"), recorded);
    }

    #[test]
    fn a_follow_up_before_the_first_reply_finds_the_folder_even_after_a_restart() {
        let home = home_without_history();
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let chat = start(&runtime, home.path());
        let (restarted, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));

        for runtime in [&runtime, &restarted] {
            let folder = folder_of(runtime, named_call(&chat.name, None));
            assert_eq!(folder.expect("the follow-up is admitted"), home.path());
        }
    }

    #[test]
    fn a_failed_turn_keeps_the_chats_folder_whether_it_resumed_or_began_anew() {
        for new_session in [true, false] {
            let home = home_without_history();
            let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
            let chat = start(&runtime, home.path());
            named_turn(&runtime, &events, 1, &chat, home.path(), false);
            let (failing, failing_events) = failing_runtime(home.path());

            let outcome = named_turn(
                &failing,
                &failing_events,
                2,
                &chat,
                home.path(),
                new_session,
            );

            assert!(
                matches!(outcome, ChatStageKind::Failed { .. }),
                "{new_session}: {outcome:?}"
            );
            assert_eq!(
                runtime
                    .records
                    .sessions
                    .recall(&SessionKey::named(&chat))
                    .expect("the resume record reads"),
                None,
                "{new_session}: the failed turn is forgotten"
            );
            let folder = folder_of(&runtime, named_call(&chat.name, None));
            assert_eq!(
                folder.expect("the follow-up is admitted"),
                home.path(),
                "{new_session}"
            );
        }
    }

    #[test]
    fn an_unknown_chat_takes_the_asks_folder_and_without_one_is_refused() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let seeded = ChatName::new("seeded").expect("a valid name");
        let nobody = ChatName::new("nobody").expect("a valid name");

        let folder = folder_of(&runtime, named_call(&seeded, Some(home.path())));
        let refused =
            folder_of(&runtime, named_call(&nobody, None)).expect_err("nothing names a folder");

        assert_eq!(folder.expect("the ask's folder seeds it"), home.path());
        assert_eq!(
            folder_of(&runtime, named_call(&seeded, None)).expect("the follow-up is admitted"),
            home.path()
        );
        assert!(matches!(refused, ChatError::UnknownChat), "{refused:?}");
        assert_eq!(RpcErrorCode::from(&refused), RpcErrorCode::InvalidRequest);
    }

    #[test]
    fn cancelling_a_waiting_ask_cannot_choose_the_first_asks_folder() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let (runtime, _) = replying_runtime(home.path());
        let name = named_key("plans").name;
        let first = runtime
            .prepare_ask(named_call(&name, Some(home.path())))
            .unwrap();
        let waiting = runtime
            .prepare_ask(named_call(&name, Some(other.path())))
            .unwrap();

        let id = runtime
            .save_unstarted(waiting, first.seed().map(PathBuf::from))
            .unwrap();
        assert_eq!(
            runtime.history.get(id).unwrap().project.as_deref(),
            Some(home.path())
        );
        assert_eq!(runtime.resolve(first).unwrap().workdir, home.path());
    }

    #[test]
    fn a_named_chat_keeps_the_question_when_its_folder_disappears() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let (runtime, events) = replying_runtime(home.path());
        let chat = start(&runtime, work.path());
        work.close().unwrap();
        let job = runtime.prepare_ask(named_call(&chat.name, None)).unwrap();
        let ChatStageKind::Failed {
            code: RpcErrorCode::InvalidRequest,
            history_entry_id: Some(id),
            ..
        } = run(&runtime, &events, 1, job)
        else {
            panic!("expected a saved failure");
        };
        assert_eq!(runtime.history.get(id).unwrap().content.chat(), Some(&chat));
    }

    #[test]
    fn a_missing_folder_never_becomes_a_chats_folder() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let session = ChatName::new("plans").expect("a valid name");

        let missing = folder_of(
            &runtime,
            named_call(&session, Some(&home.path().join("gone"))),
        );
        let seeded = folder_of(&runtime, named_call(&session, Some(home.path())));

        assert!(
            matches!(
                missing,
                Err(ChatError::Assistant(AssistantError::NoWorkdir(_)))
            ),
            "{missing:?}"
        );
        assert_eq!(seeded.expect("the ask's folder seeds it"), home.path());
    }

    #[test]
    fn a_transcripts_followers_hear_when_its_chats_are_renamed_or_deleted() {
        let home = tempfile::tempdir().expect("a temp home");
        let (mut runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let (tell, told) = channel();
        runtime.session_events = SessionEventEmitter::forwarded_by(move |event| {
            let _ = tell.send(event);
        });
        let (entry, path) = ended_transcript(&runtime, home.path(), SAID);
        let job = runtime.prepare_ask(quoting(home.path(), entry, SAID));
        let job = job.expect("the chat starts");
        let chat = job.chat().expect("it has a name");
        replied(run(&runtime, &events, 1, job));
        let other = start(&runtime, home.path());
        named_turn(&runtime, &events, 2, &other, home.path(), false);
        assert_eq!(told.try_iter().count(), 0);
        let hears = || {
            let expected = SessionEvent::changed(&path);
            assert_ne!(expected, SessionEvent::TranscriptChanged(None));
            assert_eq!(told.try_iter().collect::<Vec<_>>(), [expected]);
        };

        let name = ChatName::new("Trip").expect("a valid name");
        let renamed = runtime.rename_chat(&chat, name).expect("it is renamed");
        hears();
        runtime.delete_chat(&renamed).expect("it is deleted");
        hears();
        runtime.delete_chat(&other).expect("it is deleted");
        assert_eq!(told.try_iter().count(), 0, "it is about no transcript");
    }

    #[test]
    fn deleting_a_chat_forgets_its_folder() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let chat = start(&runtime, home.path());
        named_turn(&runtime, &events, 1, &chat, home.path(), false);

        assert!(runtime.delete_chat(&chat).expect("the chat is deleted"));
        assert!(
            !runtime.delete_chat(&chat).expect("a missing chat succeeds"),
            "nothing is left to delete"
        );

        let (restarted, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        for runtime in [&runtime, &restarted] {
            assert!(matches!(
                folder_of(runtime, named_call(&chat.name, None)),
                Err(ChatError::UnknownChat)
            ));
        }
    }

    #[test]
    fn a_renamed_chat_keeps_its_folder_session_and_asks_under_the_new_name_only() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let chat = start(&runtime, home.path());
        named_turn(&runtime, &events, 1, &chat, home.path(), false);

        let renamed = runtime
            .rename_chat(&chat, ChatName::new(" Trip ").expect("a valid name"))
            .expect("the chat is renamed");

        assert_eq!(renamed.name.as_str(), "Trip");
        assert_eq!(
            folder_of(&runtime, named_call(&renamed.name, None)).expect("the new name runs"),
            home.path()
        );
        assert!(matches!(
            folder_of(&runtime, named_call(&chat.name, None)),
            Err(ChatError::UnknownChat)
        ));
        assert!(
            chats(&runtime)
                .iter()
                .all(|entry| entry.content.chat() == Some(&renamed)),
            "its asks follow the name"
        );
        named_turn(&runtime, &events, 2, &renamed, home.path(), false);
        assert_eq!(
            log.lock().expect("not poisoned").sessions,
            [None, Some("session-1".to_owned())],
            "the next ask resumes the assistant session"
        );
        assert_eq!(
            runtime
                .rename_chat(&renamed, renamed.name.clone())
                .expect("a no-op"),
            renamed
        );
        assert!(matches!(
            runtime.rename_chat(&chat, chat.name.clone()),
            Err(ChatError::UnknownChat)
        ));
    }

    #[test]
    fn a_started_chat_never_resumes_a_session_left_under_its_name() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        runtime
            .records
            .sessions
            .record(SessionKey::named(&named_key("hello")), "stale")
            .expect("a leftover resume record");

        let job = runtime
            .prepare_ask(AskCall {
                chat: ChatChoice::Start {
                    workdir: home.path().to_path_buf(),
                    quote: None,
                },
                ..call("hello", home.path())
            })
            .expect("the chat starts");
        assert_eq!(job.chat(), Some(named_key("hello")));
        run(&runtime, &events, 1, job);

        assert_eq!(log.lock().expect("not poisoned").sessions, [None]);
    }

    #[test]
    fn a_rename_to_a_taken_name_leaves_the_chat_whole() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let chat = start(&runtime, home.path());
        let other = start(&runtime, home.path());
        named_turn(&runtime, &events, 1, &chat, home.path(), false);
        let ghost = named_key("ghost");
        let saved = runtime.history.save_ask(NewAsk {
            slot: None,
            request: "kept by history alone",
            quote: None,
            transcript: None,
            reply: Some("ok"),
            workdir: home.path(),
            resume: None,
            chat: Some(ghost.clone()),
            created_at_ms: now_ms(),
            duration_ms: 1,
            failure: None,
        });
        saved.expect("the ask is saved");
        let key = SessionKey::named(&chat);
        let session = runtime.records.sessions.recall(&key).expect("reads");

        for taken in [other.name, ghost.name] {
            let result = runtime.rename_chat(&chat, taken.clone());
            assert!(
                matches!(result, Err(ChatError::NameTaken)),
                "{taken:?} {result:?}"
            );
            assert_eq!(
                folder_of(&runtime, named_call(&chat.name, None)).expect("the old name runs"),
                home.path()
            );
            assert_eq!(
                runtime.records.sessions.recall(&key).expect("reads"),
                session
            );
        }
        assert!(session.is_some(), "the chat had a session to keep");
    }

    #[test]
    fn a_follow_up_behind_a_delete_saves_and_records_nothing_under_its_name() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let chat = start(&runtime, home.path());
        named_turn(&runtime, &events, 1, &chat, home.path(), false);
        let follow_up = runtime
            .prepare_ask(named_call(&chat.name, None))
            .expect("the follow-up is taken");

        runtime.delete_chat(&chat).expect("the chat is deleted");
        let outcome = run(&runtime, &events, 2, follow_up);

        let key = SessionKey::named(&chat);
        assert!(
            matches!(
                outcome,
                ChatStageKind::Failed {
                    code: RpcErrorCode::InvalidRequest,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert!(
            chats(&runtime).is_empty(),
            "no reply saves after the delete"
        );
        assert_eq!(runtime.records.sessions.recall(&key).expect("reads"), None);
        assert_eq!(runtime.records.folders.recall(&key).expect("reads"), None);
    }

    #[test]
    fn a_seeded_ask_behind_a_delete_starts_its_chat_in_its_own_folder() {
        let home = tempfile::tempdir().expect("a temp home");
        let elsewhere = home.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).expect("another folder");
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let chat = start(&runtime, home.path());
        named_turn(&runtime, &events, 1, &chat, home.path(), false);
        let seeded = runtime
            .prepare_ask(named_call(&chat.name, Some(&elsewhere)))
            .expect("the ask is taken");

        runtime.delete_chat(&chat).expect("the chat is deleted");
        let outcome = run(&runtime, &events, 2, seeded);

        assert!(matches!(outcome, ChatStageKind::Replied(..)), "{outcome:?}");
        let folder = folder_of(&runtime, named_call(&chat.name, None));
        assert_eq!(folder.expect("the follow-up is admitted"), elsewhere);
    }

    fn run(
        runtime: &ChatRuntime,
        events: &std::sync::mpsc::Receiver<ChatStage>,
        ticket: u64,
        job: impl Into<AskJob>,
    ) -> ChatStageKind {
        let job = job.into();
        let assistant_id = job.assistant_id;
        runtime.execute(Ticket(ticket), ChatJob::Ask(job), &JobControl::never());
        let mut steps = Vec::new();
        loop {
            let stage = events.recv().expect("a stage arrives");
            assert_eq!(stage.ticket, Ticket(ticket));
            assert_eq!(stage.assistant_id, assistant_id);
            match stage.kind {
                ChatStageKind::Working(step) => steps.push(step),
                ended => {
                    assert!(steps.starts_with(&[Step::Thinking]), "{steps:?}");
                    if steps.len() > 1 {
                        // The fake steps thinking, reading twice, searching:
                        // repeats collapse, the opening thinking is not resent.
                        assert_eq!(steps, [Step::Thinking, Step::Reading, Step::Searching]);
                    }
                    return ended;
                }
            }
        }
    }

    fn replied(kind: ChatStageKind) -> String {
        match kind {
            ChatStageKind::Replied(reply) => reply.text,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    #[test]
    fn an_explicit_chat_assistant_does_not_change_the_shared_choice() {
        let directory = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let assistant_factory = move |assistant_id| {
            assert_eq!(assistant_id, AssistantId::ClaudeCode);
            FakeAssistant(Arc::clone(&log))
        };
        let (runtime, events) = runtime_with(directory.path(), assistant_factory);
        let written = runtime
            .settings
            .modify(aria_settings::SettingsPatch {
                assistant_id: Some(AssistantId::Codex),
                ..Default::default()
            })
            .unwrap()
            .revision;

        let reply = run(
            &runtime,
            &events,
            1,
            request("hello", directory.path(), false),
        );

        assert_eq!(replied(reply), "reply 1");
        let snapshot = runtime.settings.snapshot().unwrap();
        assert_eq!(snapshot.settings.assistant_id, Some(AssistantId::Codex));
        assert_eq!(snapshot.revision, written, "the chat writes no setting");
    }

    #[test]
    fn a_cancelled_ask_keeps_its_question_without_starting_the_assistant() {
        let home = tempfile::tempdir().expect("a temp home");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&log));
        let ask = named("When?", "first", home.path());
        let assistant_id = ask.assistant_id;

        let control = JobControl::never();
        control.cancel();

        runtime.execute(Ticket(9), ChatJob::Ask(ask.into()), &control);

        assert!(log.lock().expect("not poisoned").prompts.is_empty());
        let stage = events.recv().expect("the refusal arrives");
        assert_eq!(stage.ticket, Ticket(9));
        assert_eq!(stage.assistant_id, assistant_id);
        let ChatStageKind::Failed {
            code: RpcErrorCode::Cancelled,
            history_entry_id,
            ..
        } = stage.kind
        else {
            panic!("unexpected {stage:?}");
        };
        let saved = chats(&runtime);
        let [saved] = saved.as_slice() else {
            panic!("one chat, got {}", saved.len());
        };
        assert_eq!(history_entry_id, Some(saved.id));
        assert_eq!(saved.text, "When?");
        assert_eq!(saved.content.chat(), Some(&named_key("first")));
    }

    #[test]
    fn turns_chain_until_a_new_chat_is_asked_for() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));

        let first = run(&runtime, &events, 1, request("one", work, false));
        run(&runtime, &events, 2, request("two", work, false));
        run(&runtime, &events, 3, request("three", work, true));

        assert_eq!(replied(first), "reply 1");
        assert_eq!(
            log.lock().expect("not poisoned").sessions,
            [None, Some("session-1".to_owned()), None],
            "the second turn continues the first; `new_session` forgets it"
        );
    }

    #[test]
    fn chats_are_kept_per_assistant_and_directory() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let elsewhere = tempfile::tempdir().expect("another directory");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));

        run(&runtime, &events, 1, request("one", work, false));
        run(
            &runtime,
            &events,
            2,
            request("two", elsewhere.path(), false),
        );
        let mut codex = request("three", work, false);
        codex.assistant_id = AssistantId::Codex;
        run(&runtime, &events, 3, codex);
        run(&runtime, &events, 4, request("four", work, false));
        run(
            &runtime,
            &events,
            5,
            request("five", elsewhere.path(), false),
        );

        assert_eq!(
            log.lock().expect("not poisoned").sessions,
            [
                None,
                None,
                None,
                Some("session-1".to_owned()),
                Some("session-2".to_owned())
            ],
            "each key continues its own chat"
        );
    }

    #[test]
    fn two_named_chats_in_one_directory_resume_their_own_sessions() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));

        run(&runtime, &events, 1, named("one", "first", work));
        run(&runtime, &events, 2, named("two", "second", work));
        run(&runtime, &events, 3, named("three", "first", work));
        run(&runtime, &events, 4, named("four", "second", work));

        assert_eq!(
            log.lock().expect("not poisoned").sessions,
            [
                None,
                None,
                Some("session-1".to_owned()),
                Some("session-2".to_owned())
            ],
            "each name continues its own chat"
        );
    }

    #[test]
    fn a_deleted_chat_leaves_history_and_its_next_ask_starts_afresh() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));
        run(&runtime, &events, 1, named("one", "first", work));
        run(&runtime, &events, 2, named("two", "second", work));

        runtime
            .delete_chat(&named_key("first"))
            .expect("the chat is deleted");
        run(&runtime, &events, 3, named("three", "first", work));
        run(&runtime, &events, 4, named("four", "second", work));

        assert_eq!(
            log.lock().expect("not poisoned").sessions,
            [None, None, None, Some("session-2".to_owned())],
            "only the deleted chat starts afresh"
        );
        assert_eq!(
            chats(&runtime)
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            ["four", "three", "two"]
        );
    }

    #[test]
    fn forgetting_drops_only_the_asked_chat_even_when_the_ask_fails() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let elsewhere = tempfile::tempdir().expect("another directory");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));
        run(&runtime, &events, 1, request("one", work, false));
        run(
            &runtime,
            &events,
            2,
            request("two", elsewhere.path(), false),
        );
        let (failing, failing_events) = runtime_with(work, missing_cli);

        let outcome = run(&failing, &failing_events, 3, request("three", work, true));

        assert!(
            matches!(outcome, ChatStageKind::Failed { .. }),
            "{outcome:?}"
        );
        let record = std::fs::read_to_string(work.join(SESSION_FILE)).expect("a record exists");
        assert!(!record.contains("session-1"), "{record}");
        assert!(record.contains("session-2"), "{record}");
    }

    #[test]
    fn a_signed_out_turn_says_so_and_keeps_the_chat() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));
        run(&runtime, &events, 1, request("one", work, false));
        let (failing, failing_events) =
            runtime_with(work, |_assistant_id| FailingAssistant { signed_out: true });

        let outcome = run(&failing, &failing_events, 2, request("two", work, false));

        let ChatStageKind::Failed { code, message, .. } = outcome else {
            panic!("unexpected {outcome:?}");
        };
        let record = std::fs::read_to_string(work.join(SESSION_FILE)).expect("a record");
        assert_eq!(code, RpcErrorCode::AssistantSignedOut);
        assert_eq!(message, "Claude Code isn't signed in; sign in");
        assert!(record.contains("session-1"), "{record}");
    }

    fn write_cli(binary: &Path, script: &[u8]) {
        use aria_primitives::process::{self, Bounds, Capture};
        use std::process::Command;

        // A child writes the executable so concurrent forks cannot inherit
        // a writable descriptor and make Linux refuse to execute it.
        let written = process::run(
            Command::new("/usr/bin/tee").env_clear().arg(binary),
            script,
            Bounds {
                timeout: Duration::from_secs(5),
                stdout: Capture::KeepHead(0),
                stderr: Capture::KeepHead(0),
            },
            &CancelToken::never(),
        )
        .expect("writes the fake CLI");
        assert!(written.status.success());
        std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn codex_turn_with_unreadable_credentials(work: &Path) -> ChatStageKind {
        let binary = work.join("codex");
        write_cli(
            &binary,
            br#"#!/bin/sh
case "$*" in
    *"mcp list --json") echo '[]' ;;
    *"exec "*)
        /bin/cat >/dev/null
        echo '{"type":"turn.failed","error":{"message":"provider-secret"}}'
        exit 1 ;;
    "login status")
        : > "$0.checked"
        echo 'Error checking login status: credential-secret' >&2
        exit 1 ;;
    *) exit 9 ;;
esac
"#,
        );
        let home = work.to_owned();
        let (runtime, events) = runtime_with(work, move |id| {
            CliAssistant::for_id(id, &home, &CliConfig::default())
                .unwrap()
                .with_binary(binary.clone())
        });
        let mut ask = request("two", work, false);
        ask.assistant_id = AssistantId::Codex;
        let outcome = run(&runtime, &events, 2, ask);
        assert!(work.join("codex.checked").exists());
        outcome
    }

    #[test]
    fn an_unchecked_codex_failure_keeps_provider_text_out_of_the_event() {
        let directory = tempfile::tempdir().unwrap();
        let outcome = codex_turn_with_unreadable_credentials(directory.path());
        let ChatStageKind::Failed { code, message, .. } = outcome else {
            panic!("unexpected {outcome:?}");
        };
        assert_eq!(code, RpcErrorCode::AssistantFailed);
        assert_eq!(
            message,
            "the assistant failed: the provider reported an error"
        );
    }

    #[test]
    fn a_chat_resumes_after_credentials_become_readable_again() {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));
        let ask = |text| ChatRequest {
            assistant_id: AssistantId::Codex,
            ..request(text, work, false)
        };

        assert_eq!(replied(run(&runtime, &events, 1, ask("one"))), "reply 1");
        let failure = codex_turn_with_unreadable_credentials(work);
        assert!(matches!(
            failure,
            ChatStageKind::Failed {
                code: RpcErrorCode::AssistantFailed,
                ..
            }
        ));
        assert_eq!(replied(run(&runtime, &events, 3, ask("three"))), "reply 2");
        assert_eq!(
            log.lock().unwrap().sessions,
            [None, Some("session-1".to_owned())]
        );
    }

    #[test]
    fn a_failed_resume_forgets_the_session() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(work, logging_assistants(&log));
        run(&runtime, &events, 1, request("one", work, false));
        let (failing, failing_events) = failing_runtime(work);

        let outcome = run(&failing, &failing_events, 2, request("two", work, false));

        let ChatStageKind::Failed { code, .. } = outcome else {
            panic!("unexpected {outcome:?}");
        };
        let record = std::fs::read_to_string(work.join(SESSION_FILE)).expect("a record");
        assert_eq!(code, RpcErrorCode::AssistantFailed);
        assert!(!record.contains("session-1"), "{record}");
    }

    use std::os::unix::fs::PermissionsExt;

    /// A home with a settings file, a project root holding one git repo, and
    /// optionally that repo in focus.
    fn home_with_project(focused: bool) -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().expect("a temp home");
        std::fs::create_dir(home.path().join(".aria")).expect("the aria directory");
        let roots = home.path().join("code");
        let repo = roots.join("Writ");
        std::fs::create_dir_all(repo.join(".git")).expect("a repo");
        // Discovery canonicalizes, and a temp dir on macOS is a symlink, so
        // a focus written raw would name a directory discovery never saw.
        let repo = repo.canonicalize().expect("the repo resolves");
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            format!(
                "[assistant]\nproject_roots = ['{}']\nworkdir = '~'\n",
                roots.display()
            ),
        )
        .expect("the settings file");
        if focused {
            let focus = home.path().join(".aria/project");
            std::fs::write(&focus, repo.to_string_lossy().as_bytes()).expect("the focus file");
            // The reader refuses a focus file others could write.
            std::fs::set_permissions(&focus, std::fs::Permissions::from_mode(0o600))
                .expect("a private focus file");
        }
        (home, repo)
    }

    fn resolve_target_in(home: &Path) -> Result<ChatTarget, ResolveError> {
        let (runtime, _events) = runtime_with(home, logging_assistants(&Arc::default()));
        runtime.resolve_target()
    }

    #[test]
    fn resolving_takes_the_project_in_focus_over_the_configured_directory() {
        let (home, repo) = home_with_project(true);

        let target = resolve_target_in(home.path()).expect("the focus resolves");

        assert_eq!(target.workdir, repo);
    }

    #[test]
    fn resolving_falls_back_to_the_configured_directory() {
        let home = tempfile::tempdir().expect("a temp home");
        std::fs::create_dir(home.path().join(".aria")).expect("the aria directory");
        let pinned = home.path().join("pinned");
        std::fs::create_dir(&pinned).expect("the pinned directory");
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            format!(
                "[assistant]\nid = 'codex'\nworkdir = '{}'\n",
                pinned.display()
            ),
        )
        .expect("the settings file");

        let target = resolve_target_in(home.path()).expect("the configured directory resolves");

        assert_eq!(target.workdir, pinned.canonicalize().unwrap());
        assert_eq!(target.assistant_id, AssistantId::Codex);
    }

    #[test]
    fn resolving_a_file_as_a_working_directory_is_an_invalid_request() {
        let (home, _) = home_with_project(false);
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            "[assistant]\nworkdir = '~/.aria/settings.toml'\n",
        )
        .unwrap();

        let error = resolve_target_in(home.path()).unwrap_err();

        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::InvalidRequest);
        assert!(matches!(error, ResolveError::Directory(_)));
    }

    #[test]
    fn resolving_without_a_project_reuses_a_private_folder_for_new_chats() {
        let home = tempfile::tempdir().expect("a temp home");
        let (runtime, events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let target = runtime.resolve_target().expect("a general chat target");
        let folder = home.path().canonicalize().unwrap().join(".aria/general");
        assert_eq!(target.workdir, folder);
        assert_eq!(
            folder.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(runtime.resolve_target().unwrap(), target);

        let job = runtime
            .prepare_ask(AskCall {
                assistant_id: target.assistant_id,
                chat: ChatChoice::Start {
                    workdir: target.workdir,
                    quote: None,
                },
                ..call("hello", &folder)
            })
            .expect("a new chat starts");
        let chat = job.chat().unwrap();
        replied(run(&runtime, &events, 1, job));
        assert_eq!(runtime.folder(&chat, None).unwrap(), folder);
    }

    #[test]
    fn resolving_refuses_a_link_in_place_of_the_general_folder() {
        let home = tempfile::tempdir().unwrap();
        let (runtime, _events) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        std::os::unix::fs::symlink(home.path(), home.path().join(".aria/general")).unwrap();

        let error = runtime.resolve_target().unwrap_err();

        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::Internal);
        assert!(matches!(error, ResolveError::GeneralDirectory(_)));
    }

    #[test]
    fn listing_personal_skills_without_focus_skips_project_discovery() {
        for id in [
            AssistantId::ClaudeCode,
            AssistantId::LocalModel,
            AssistantId::Codex,
            AssistantId::Antigravity,
        ] {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir(home.path().join(".aria")).unwrap();
            std::fs::write(
                home.path().join(".aria/settings.toml"),
                format!(
                    "[assistant]\nid = '{}'\nproject_roots = ['~/missing']\n",
                    id.name()
                ),
            )
            .unwrap();
            let (runtime, _) = runtime_with(home.path(), logging_assistants(&Arc::default()));
            assert_eq!(
                runtime.chat_skills(&CancelToken::never()).unwrap(),
                (id, vec![])
            );
        }
    }

    #[test]
    fn listing_skills_refuses_a_network_folder_that_chats_still_use() {
        let home = tempfile::tempdir().unwrap();
        let share = home.path().canonicalize().unwrap().join("share");
        std::fs::create_dir(&share).unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            "[assistant]\nid = 'claude-code'\nworkdir = '~/share'\n",
        )
        .unwrap();
        let (runtime, _) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let workdir = |mounts: Mounts| {
            runtime.skills_workdir(&runtime.chat_config(), &mounts, &CancelToken::never())
        };

        assert_eq!(workdir(Mounts::load().unwrap()).unwrap(), share);
        assert!(matches!(
            workdir(Mounts::from_network([share.clone()])),
            Err(ResolveError::Directory(_))
        ));
        assert_eq!(runtime.resolve_target().unwrap().workdir, share);
    }

    #[test]
    fn an_unreadable_skill_catalog_is_not_an_empty_list() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            "[assistant]\nid = 'codex'\n",
        )
        .unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        std::fs::write(home.path().join(".codex/config.toml"), "invalid = [").unwrap();
        let (runtime, _) = runtime_with(home.path(), logging_assistants(&Arc::default()));
        let error = runtime.chat_skills(&CancelToken::never()).unwrap_err();
        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::AssistantFailed);
    }

    #[test]
    fn resolving_does_not_substitute_a_general_folder_for_a_bad_project_root() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();
        std::fs::write(
            home.path().join(".aria/settings.toml"),
            "[assistant]\nproject_roots = ['~/missing']\n",
        )
        .unwrap();

        let error = resolve_target_in(home.path()).unwrap_err();

        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::InvalidRequest);
        assert!(matches!(error, ResolveError::Projects(_)));
    }

    #[test]
    fn resolving_reports_conflicting_project_names_even_with_a_configured_folder() {
        let (home, repo) = home_with_project(false);
        std::fs::create_dir_all(repo.with_file_name("Wri-t").join(".git")).unwrap();

        let error = resolve_target_in(home.path()).unwrap_err();

        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::InvalidRequest);
        assert!(matches!(error, ResolveError::Projects(_)));
    }

    #[test]
    fn a_folder_gone_by_the_asks_turn_fails_as_invalid() {
        let directory = tempfile::tempdir().expect("test directory");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, events) = runtime_with(directory.path(), logging_assistants(&log));

        let outcome = run(
            &runtime,
            &events,
            1,
            request("hi", Path::new("/nonexistent/repo"), false),
        );

        assert!(
            matches!(
                outcome,
                ChatStageKind::Failed {
                    code: RpcErrorCode::InvalidRequest,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    fn missing_cli(id: AssistantId) -> CliAssistant {
        CliAssistant::for_id(id, Path::new("/nonexistent"), &CliConfig::default())
            .unwrap()
            .with_binary("/nonexistent/claude".into())
    }

    #[test]
    fn a_missing_binary_is_reported_as_unavailable_with_its_reason() {
        let directory = tempfile::tempdir().expect("test directory");
        let work = directory.path();
        let (runtime, events) = runtime_with(work, missing_cli);

        let outcome = run(&runtime, &events, 1, request("hi", work, false));

        match outcome {
            ChatStageKind::Failed { code, message, .. } => {
                assert_eq!(code, RpcErrorCode::AssistantUnavailable);
                assert!(message.contains("/nonexistent/claude"), "{message}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// An assistant that answers only when told to, so a test can hold a chat
    /// open and watch what the actor does with the next one.
    pub(in crate::daemon::chat) struct ParkedAssistant {
        pub(in crate::daemon::chat) started: Sender<u64>,
        pub(in crate::daemon::chat) release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl Assistant for ParkedAssistant {
        type Session = ParkedSession;

        fn sign_in(
            &self,
            _method: SignInMethod,
            _cancel: &CancelToken,
            _progress: &mut dyn FnMut(SignInProgress),
        ) -> Result<(), SignInError> {
            Err(SignInError::Unsupported)
        }

        fn models(&self, _cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError> {
            Err(AssistantError::Failed(
                "a parked assistant only takes turns".to_owned(),
            ))
        }

        fn check_ready(&self, _cancel: &CancelToken) -> AssistantStatus {
            AssistantStatus::Ready
        }

        fn open(&self, _spec: SessionSpec<'_>) -> Self::Session {
            ParkedSession {
                started: self.started.clone(),
                release: Arc::clone(&self.release),
                resume: None,
            }
        }

        fn run_prompt(
            &self,
            _request: &PromptRun<'_>,
            _cancel: &CancelToken,
            _timeout: Duration,
        ) -> Result<PromptAnswer, AssistantError> {
            Err(AssistantError::Failed(
                "a parked assistant only takes turns".to_owned(),
            ))
        }
    }

    pub(in crate::daemon::chat) struct ParkedSession {
        started: Sender<u64>,
        release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
        resume: Option<String>,
    }

    impl Session for ParkedSession {
        fn prompt(
            &mut self,
            text: &str,
            _steps: &mut dyn StepSink,
            cancel: &CancelToken,
            _timeout: Duration,
        ) -> Result<String, AssistantError> {
            let turn: u64 = text.parse().expect("prompts are turn numbers");
            let _ = self.started.send(turn);
            if !park(&self.release, cancel) {
                return Err(AssistantError::Cancelled);
            }
            self.resume = Some(format!("session-{turn}"));
            Ok(format!("reply {turn}"))
        }

        fn resume_id(&self) -> Option<&str> {
            self.resume.as_deref()
        }
    }

    /// Waits for a release or the deadline. Returns `false` when cancelled first.
    fn park(release: &Mutex<std::sync::mpsc::Receiver<()>>, cancel: &CancelToken) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            // Held only to look, since a job waiting under the lock would keep the other from
            // seeing its cancel.
            let released = release.lock().expect("not poisoned").try_recv();
            if released.is_ok() || std::time::Instant::now() >= deadline {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// What a parked delivery reports as it starts, since it has no ticket
    /// its caller knows.
    pub(in crate::daemon::chat) const DELIVERY: u64 = u64::MAX;
    /// What a parked delivery reports as a cancel ends it.
    pub(in crate::daemon::chat) const DELIVERY_CANCELLED: u64 = u64::MAX - 1;

    impl ChatRuntime {
        /// Every job parks until released, reporting its ticket as it starts,
        /// so a test sees only how the actor schedules it. A delivery types
        /// once released.
        pub(in crate::daemon::chat) fn parking(
            mut self,
            started: Sender<u64>,
            release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
        ) -> Self {
            let overrides = self.assistant_overrides.as_mut().expect("a test runtime");
            let (deliver_started, deliver_release) = (started.clone(), Arc::clone(&release));
            overrides.execute = Box::new(move |runtime, ticket, job, control| {
                let _ = started.send(ticket.0);
                if !park(&release, control.cancellation()) {
                    runtime.cancel_unstarted(ticket, job.assistant_id(), None);
                }
            });
            overrides.deliver = Some(Box::new(move |_call, control| {
                let _ = deliver_started.send(DELIVERY);
                if park(&deliver_release, control.cancellation()) {
                    Ok(DeliveryOutcome::Inserted)
                } else {
                    let _ = deliver_started.send(DELIVERY_CANCELLED);
                    Err(ChatError::Delivery(DeliveryError::Cancelled))
                }
            }));
            self
        }
    }
}
