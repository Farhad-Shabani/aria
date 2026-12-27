//! Runs the final pass over ended sessions and keeps transcripts searchable. It
//! does one thing at a time, and stays out of the way of whatever the person
//! does.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use aria_platform::power;
use aria_primitives::error_chain;
use aria_primitives::thread::lower_scheduling_class;

use super::runtime::SystemTranscriptionState;

const RETRY: Duration = Duration::from_secs(60);
/// How long the daemon gets to start before the worker looks.
const START: Duration = Duration::from_secs(5);
const LOOK_AGAIN: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct Wake {
    asked: Mutex<Asked>,
    changed: Condvar,
}

#[derive(Default)]
struct Asked {
    is_due: bool,
    is_stopping: bool,
}

impl Wake {
    pub(super) fn look(&self) {
        self.lock().is_due = true;
        self.changed.notify_all();
    }

    pub(super) fn stop(&self) {
        self.lock().is_stopping = true;
        self.changed.notify_all();
    }

    /// Returns `false` once the worker must end.
    pub(super) fn wait(&self, most: Duration) -> bool {
        let (mut asked, _) = self
            .changed
            .wait_timeout_while(self.lock(), most, |asked| {
                !asked.is_due && !asked.is_stopping
            })
            .unwrap_or_else(PoisonError::into_inner);
        asked.is_due = false;
        !asked.is_stopping
    }

    /// Returns `false` once the pass must end.
    fn pause(&self) -> bool {
        let (asked, _) = self
            .changed
            .wait_timeout_while(self.lock(), LOOK_AGAIN, |asked| !asked.is_stopping)
            .unwrap_or_else(PoisonError::into_inner);
        !asked.is_stopping
    }

    fn is_stopping(&self) -> bool {
        self.lock().is_stopping
    }

    fn lock(&self) -> MutexGuard<'_, Asked> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The worker ends once `state` is gone or `wake` stops it.
pub(super) fn spawn(
    state: Weak<SystemTranscriptionState>,
    wake: Arc<Wake>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("aria-final-pass".into())
        .spawn(move || {
            lower_scheduling_class();
            #[cfg(target_os = "macos")]
            let _power = power::on_power_mode_change({
                let wake = Arc::clone(&wake);
                move || wake.look()
            });
            let mut rest = START;
            while wake.wait(rest) {
                let Some(state) = state.upgrade() else {
                    return;
                };
                rest = RETRY;
                let cancel = CancelToken::never();
                if !go_on(&state, &wake, &cancel) {
                    continue;
                }
                state.update_search(|| go_on(&state, &wake, &cancel));
                // One pass at a time, so search has its words before the next
                // pass.
                if improve_next(&state, &wake) {
                    wake.look();
                }
            }
        })
}

/// Returns whether another pass may be waiting.
fn improve_next(state: &SystemTranscriptionState, wake: &Wake) -> bool {
    if wake.is_stopping() || state.is_dictating() || power::is_saving() || state.is_taken() {
        return false;
    }
    state
        .improve_next(|cancel| go_on(state, wake, cancel))
        .unwrap_or_else(|error| {
            tracing::warn!(error = %error_chain(&error), "a final pass failed");
            false
        })
}

/// Dictation pauses a pass. Low Power Mode can last hours, so it releases
/// the models and leaves the session waiting for another turn.
fn go_on(state: &SystemTranscriptionState, wake: &Wake, cancel: &CancelToken) -> bool {
    loop {
        if cancel.is_cancelled() || wake.is_stopping() || power::is_saving() {
            return false;
        }
        if !state.is_dictating() {
            return !state.is_taken();
        }
        if !wake.pause() {
            return false;
        }
    }
}
