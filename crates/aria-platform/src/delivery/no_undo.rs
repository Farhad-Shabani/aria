#[cfg(feature = "test-util")]
use std::sync::{Arc, Mutex};

use super::UndoOutcome;

#[cfg(feature = "test-util")]
struct TestInsertion {
    field: Arc<Mutex<String>>,
    text: String,
}

#[derive(Clone, Default)]
pub struct DictationUndo {
    #[cfg(feature = "test-util")]
    test_field: Arc<Mutex<Option<TestInsertion>>>,
}

#[derive(Debug)]
pub enum Deselect {}

impl std::fmt::Debug for DictationUndo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DictationUndo").finish_non_exhaustive()
    }
}

impl DictationUndo {
    pub fn discard(&self) {
        #[cfg(feature = "test-util")]
        {
            *self
                .test_field
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = None;
        }
    }

    pub fn before_passing(&self) -> bool {
        false
    }

    pub fn undo(&self) -> UndoOutcome {
        #[cfg(feature = "test-util")]
        {
            let Some(insertion) = self
                .test_field
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            else {
                return UndoOutcome::Refused;
            };
            let mut value = insertion
                .field
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let Some(prefix) = value.strip_suffix(&insertion.text) else {
                return UndoOutcome::Refused;
            };
            let prefix = prefix.to_owned();
            *value = prefix;
            UndoOutcome::Removed
        }
        #[cfg(not(feature = "test-util"))]
        {
            UndoOutcome::Refused
        }
    }

    pub fn deselect_on_refocus<G>(
        &self,
        _worker: &mut Option<Deselect>,
        _admit: impl Fn() -> Option<G> + Send + 'static,
    ) {
    }

    #[cfg(feature = "test-util")]
    pub fn record_test_insertion(&self, field: Arc<Mutex<String>>, text: &str) {
        *self
            .test_field
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(TestInsertion {
            field,
            text: text.to_owned(),
        });
    }
}
