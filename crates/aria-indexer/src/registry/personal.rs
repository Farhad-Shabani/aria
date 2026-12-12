use std::path::PathBuf;
use std::sync::Arc;

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::layer::vocabulary::{MatchError, PersonalRules};
use aria_platform::sqlite::{AtRest, AtRestError};
use aria_primitives::{Cause, error_chain};

use crate::dictionary::{Dictionary, DictionaryError, Stamp};

type Key = Box<dyn Fn() -> Result<Arc<AtRest>, AtRestError> + Send>;
type Learned = Box<dyn Fn(&AtRest, &CancelToken) -> Result<Vec<(String, String)>, Cause> + Send>;

/// Whether memory's pairs made it into the personal rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pairs {
    Read,
    LeftOut,
}

pub struct PersonalSources {
    pub(super) dictionary: Arc<Dictionary>,
    memory: Option<MemoryPairs>,
}

struct MemoryPairs {
    key: Key,
    /// The files a commit to memory's pairs lands in.
    files: Vec<PathBuf>,
    learned: Learned,
}

/// What any save to a personal source changes, read without opening one.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SourcesStamp {
    dictionary: Option<Stamp>,
    learned: Vec<Option<Stamp>>,
}

impl PersonalSources {
    pub fn new<K, F>(
        dictionary: Arc<Dictionary>,
        key: K,
        learned_files: Vec<PathBuf>,
        learned: F,
    ) -> Self
    where
        K: Fn() -> Result<Arc<AtRest>, AtRestError> + Send + 'static,
        F: Fn(&AtRest, &CancelToken) -> Result<Vec<(String, String)>, Cause> + Send + 'static,
    {
        Self {
            dictionary,
            memory: Some(MemoryPairs {
                key: Box::new(key),
                files: learned_files,
                learned: Box::new(learned),
            }),
        }
    }

    /// Dictionary-only rules require no storage key.
    pub fn without_memory(dictionary: Arc<Dictionary>) -> Self {
        Self {
            dictionary,
            memory: None,
        }
    }

    pub(super) fn stamp(&self) -> SourcesStamp {
        SourcesStamp {
            dictionary: self.dictionary.stamp(),
            learned: self.memory.as_ref().map_or_else(Vec::new, |memory| {
                memory.files.iter().map(|file| Stamp::read(file)).collect()
            }),
        }
    }

    /// No dictionary file means no rules, whatever memory learned. Without
    /// the storage key, or when memory's pairs can't be read, the
    /// dictionary's words still apply without those pairs.
    pub(super) fn rules(
        &self,
        cancel: &CancelToken,
    ) -> Result<(PersonalRules, Pairs), PersonalError> {
        let Some(words) = self.dictionary.words()? else {
            return Ok((PersonalRules::default(), Pairs::Read));
        };
        let (learned, pairs) = match &self.memory {
            None => (Vec::new(), Pairs::Read),
            Some(memory) => match memory.pairs(cancel) {
                Ok(learned) => (learned, Pairs::Read),
                Err(()) => (Vec::new(), Pairs::LeftOut),
            },
        };
        let rules = PersonalRules::from_stored(words, learned, cancel)?;
        Ok((rules, pairs))
    }
}

impl MemoryPairs {
    fn pairs(&self, cancel: &CancelToken) -> Result<Vec<(String, String)>, ()> {
        match (self.key)() {
            Ok(at_rest) => (self.learned)(&at_rest, cancel).map_err(|error| {
                tracing::warn!(error = %error_chain(&*error), "memory's pairs are left out, since they could not be read");
            }),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "memory's pairs are left out without the storage key");
                Err(())
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum PersonalError {
    #[error(transparent)]
    Dictionary(#[from] DictionaryError),
    #[error(transparent)]
    Rules(#[from] MatchError),
}
