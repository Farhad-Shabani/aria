//! The consolidation backlog in a persistent daemon: once at start, for
//! whatever the last daemon left, then after each lull in the owner's
//! chats. Extraction runs on the blocking pool and stops with the daemon.

use std::path::PathBuf;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::config::load_memory;
use super::storage::StorageKey;
use super::tasks::Supervised;
use aria_assistant::memory::{StoreError, run_backlog};
use aria_platform::sqlite::AtRestError;
use aria_primitives::error_chain;
use aria_settings::SettingsCache;

/// How long the chats have to go quiet before their turns are extracted.
const QUIET: Duration = Duration::from_secs(120);

enum Skipped {
    /// A run marks its chats done, so one without the words would never
    /// learn their pairs. The chats wait for a readable file.
    UnreadDictionary(aria_indexer::Error),
    NoKey(AtRestError),
    Failed(StoreError),
}

/// One nudge per recorded turn; more than one waiting says nothing new.
pub(super) fn wake_channel() -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    mpsc::channel(1)
}

pub(super) struct MemoryBacklog {
    home: PathBuf,
    cache: std::sync::Arc<SettingsCache>,
    key: std::sync::Arc<StorageKey>,
    vocabulary: std::sync::Arc<aria_indexer::Runtime>,
    wake: mpsc::Receiver<()>,
}

impl MemoryBacklog {
    pub(super) fn new(
        home: PathBuf,
        cache: std::sync::Arc<SettingsCache>,
        key: std::sync::Arc<StorageKey>,
        vocabulary: std::sync::Arc<aria_indexer::Runtime>,
        wake: mpsc::Receiver<()>,
    ) -> Self {
        Self {
            home,
            cache,
            key,
            vocabulary,
            wake,
        }
    }

    async fn consolidate(&self, shutdown: &CancellationToken) {
        let shutdown = shutdown.clone();
        let cancel = CancelToken::from_fn(move || shutdown.is_cancelled());
        let home = self.home.clone();
        let cache = std::sync::Arc::clone(&self.cache);
        let vocabulary = std::sync::Arc::clone(&self.vocabulary);
        let key = std::sync::Arc::clone(&self.key);
        let backlog = move || {
            let at_rest = key.load().map_err(Skipped::NoKey)?;
            let settings = cache.effective();
            let config = load_memory(&settings.memory, &home);
            let terms = vocabulary.list_words().map_err(Skipped::UnreadDictionary)?;
            run_backlog(config, &terms, &home, &at_rest, &cancel).map_err(Skipped::Failed)
        };
        match tokio::task::spawn_blocking(backlog).await {
            Ok(Ok(_)) => self.vocabulary.rebuild_personal(),
            Ok(Err(Skipped::UnreadDictionary(error))) => {
                tracing::warn!(error = %error_chain(&error), "the dictionary could not be read");
            }
            Ok(Err(Skipped::NoKey(error))) => {
                tracing::warn!(error = %error_chain(&error), "the memory backlog waits for the storage key");
            }
            Ok(Err(Skipped::Failed(error))) => {
                tracing::warn!(error = %error_chain(&error), "the memory backlog did not run");
            }
            Err(error) => tracing::warn!(
                reason = super::operation::join_failure(&error),
                "the memory backlog did not finish"
            ),
        }
    }

    /// Waits for a nudge, then for the chats to stay quiet.
    async fn lull(&mut self, shutdown: &CancellationToken) -> bool {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return false,
            nudged = self.wake.recv() => if nudged.is_none() { return false },
        }
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return false,
                () = tokio::time::sleep(QUIET) => return true,
                nudged = self.wake.recv() => if nudged.is_none() { return true },
            }
        }
    }
}

impl Supervised for MemoryBacklog {
    async fn run(mut self, shutdown: CancellationToken) {
        self.consolidate(&shutdown).await;
        while self.lull(&shutdown).await {
            self.consolidate(&shutdown).await;
        }
    }
}
