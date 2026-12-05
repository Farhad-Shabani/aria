use std::path::PathBuf;
use std::sync::Arc;

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::layer::vocabulary::{MatchError, PersonalRules};
use aria_platform::sqlite::AtRest;
use aria_primitives::{Cause, error_chain};

use super::Key;
use crate::dictionary::{Dictionary, DictionaryError, Stamp};

type Learned = Box<dyn Fn(&AtRest, &CancelToken) -> Result<Vec<(String, String)>, Cause> + Send>;

/// Whether memory's pairs made it into the personal rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pairs {
    Read,
    LeftOut,
}

/// Where personal rules come from: the dictionary, and the pairs memory
/// learned.
pub struct PersonalSources {
    pub(super) dictionary: Arc<Dictionary>,
    /// The files a commit to memory's pairs lands in.
    learned_files: Vec<PathBuf>,
    learned: Learned,
}

/// What any save to a personal source changes, read without opening one.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SourcesStamp {
    dictionary: Option<Stamp>,
    learned: Vec<Option<Stamp>>,
}

impl PersonalSources {
    pub fn new<F>(dictionary: Arc<Dictionary>, learned_files: Vec<PathBuf>, learned: F) -> Self
    where
        F: Fn(&AtRest, &CancelToken) -> Result<Vec<(String, String)>, Cause> + Send + 'static,
    {
        Self {
            dictionary,
            learned_files,
            learned: Box::new(learned),
        }
    }

    pub(super) fn stamp(&self) -> SourcesStamp {
        SourcesStamp {
            dictionary: self.dictionary.stamp(),
            learned: self
                .learned_files
                .iter()
                .map(|file| Stamp::read(file))
                .collect(),
        }
    }

    /// No dictionary file means no rules, whatever memory learned. Without
    /// the storage key, or when memory's pairs can't be read, the
    /// dictionary's words still apply without those pairs.
    pub(super) fn rules(
        &self,
        key: &Key,
        cancel: &CancelToken,
    ) -> Result<(PersonalRules, Pairs), PersonalError> {
        let Some(words) = self.dictionary.words()? else {
            return Ok((PersonalRules::default(), Pairs::Read));
        };
        let learned = match key() {
            Ok(at_rest) => (self.learned)(&at_rest, cancel).map_err(|error| {
                tracing::warn!(error = %error_chain(&*error), "memory's pairs are left out, since they could not be read");
            }),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "memory's pairs are left out without the storage key");
                Err(())
            }
        };
        let pairs = if learned.is_ok() {
            Pairs::Read
        } else {
            Pairs::LeftOut
        };
        let rules = PersonalRules::from_stored(words, learned.unwrap_or_default(), cancel)?;
        Ok((rules, pairs))
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum PersonalError {
    #[error(transparent)]
    Dictionary(#[from] DictionaryError),
    #[error(transparent)]
    Rules(#[from] MatchError),
}
