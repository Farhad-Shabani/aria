//! A recognition model's load: what starts it, what unloads it, and where it
//! stands.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    ChunkStream, FavoredWords, Hypothesis, Language, Recognizer, TranscriptionError,
};

type Build = dyn Fn(&CancelToken) -> Result<Box<dyn Recognizer>, TranscriptionError> + Send + Sync;

/// How often a waiter checking a cancel token wakes while another thread loads.
const STOP_POLL: Duration = Duration::from_millis(20);

/// Where a model's load stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadState {
    Unloaded,
    Loading,
    Loaded,
    Standby,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadOutcome {
    Loaded,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnloadOutcome {
    Unloaded,
    Unchanged,
}

#[derive(Clone, Copy)]
enum IdleState {
    Unloaded,
    Standby,
}

impl IdleState {
    fn into_state(self) -> State {
        match self {
            Self::Unloaded => State::Unloaded,
            Self::Standby => State::Standby,
        }
    }
}

enum State {
    Unloaded,
    Loading,
    Loaded(Arc<Box<dyn Recognizer>>),
    Standby,
    Failed,
}

impl State {
    fn load_state(&self) -> LoadState {
        match self {
            Self::Unloaded => LoadState::Unloaded,
            Self::Loading => LoadState::Loading,
            Self::Loaded(_) => LoadState::Loaded,
            Self::Standby => LoadState::Standby,
            Self::Failed => LoadState::Failed,
        }
    }
}

/// A model's load handle: it loads or unloads the model and says where the
/// load stands.
#[derive(Clone)]
pub(super) struct ModelLoader {
    shared: Arc<Shared>,
}

impl ModelLoader {
    /// Loads the model, or waits on the load already running. A failed model
    /// stays failed until a use is refused. A loaded or standby model returns
    /// at once.
    pub(super) fn load(&self, cancel: &CancelToken) -> Result<LoadOutcome, TranscriptionError> {
        self.shared.preload(cancel)
    }

    /// Drops a loaded model in place and enters standby. Does nothing in any
    /// other state.
    pub(super) fn unload(&self) -> UnloadOutcome {
        self.shared.unload()
    }

    pub(super) fn state(&self) -> LoadState {
        self.shared.state()
    }

    /// Refuses a press once the last load failed, as a call on the model does.
    pub(super) fn check_usable(&self) -> Result<(), TranscriptionError> {
        self.shared.check_usable()
    }

    /// Whether the model waits for a load nobody has started: before the
    /// first, after a refused use, or after a stopped first load.
    pub(super) fn needs_load(&self) -> bool {
        self.state() == LoadState::Unloaded
    }

    #[cfg(test)]
    pub(super) fn from_fn(
        run: impl Fn(&CancelToken) -> Result<(), TranscriptionError> + Send + Sync + 'static,
    ) -> Self {
        ModelLoad::from_fn(run).loader()
    }
}

/// A model that loads on its loader or on the first call that needs it,
/// whichever comes first, and can be unloaded in place into standby. After a
/// failed load, a call returns `ModelUnavailable` instead of loading again, so
/// a press never waits on a load that already failed. The refusal leaves it
/// unloaded, so the next call loads it.
pub(super) struct ModelLoad {
    shared: Arc<Shared>,
}

struct Shared {
    build: Box<Build>,
    state: Mutex<State>,
    changed: Condvar,
}

impl ModelLoad {
    pub(super) fn new(
        build: impl Fn(&CancelToken) -> Result<Box<dyn Recognizer>, TranscriptionError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                build: Box::new(build),
                state: Mutex::new(State::Unloaded),
                changed: Condvar::new(),
            }),
        }
    }

    #[cfg(test)]
    pub(super) fn from_fn(
        run: impl Fn(&CancelToken) -> Result<(), TranscriptionError> + Send + Sync + 'static,
    ) -> Self {
        struct StubModel;

        impl Recognizer for StubModel {
            fn validate_language(
                &self,
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                _samples: &[f32],
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                unreachable!("stub model is not decoded")
            }
        }

        Self::new(move |cancel| {
            run(cancel)?;
            Ok(Box::new(StubModel))
        })
    }

    pub(super) fn loader(&self) -> ModelLoader {
        ModelLoader {
            shared: Arc::clone(&self.shared),
        }
    }

    fn get(&self, cancel: &CancelToken) -> Result<Arc<Box<dyn Recognizer>>, TranscriptionError> {
        self.shared.get(cancel)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn state(&self) -> LoadState {
        self.lock().load_state()
    }

    /// Refuses a use once the last load failed. The refusal leaves the model
    /// unloaded, so the next use or the loader's owner loads it again.
    fn check_usable(&self) -> Result<(), TranscriptionError> {
        let mut state = self.lock();
        if matches!(*state, State::Failed) {
            *state = State::Unloaded;
            Err(TranscriptionError::ModelUnavailable)
        } else {
            Ok(())
        }
    }

    fn unload(&self) -> UnloadOutcome {
        let mut state = self.lock();
        if !matches!(*state, State::Loaded(_)) {
            return UnloadOutcome::Unchanged;
        }
        let unloaded = std::mem::replace(&mut *state, State::Standby);
        drop(state);
        drop(unloaded);
        UnloadOutcome::Unloaded
    }

    fn get(&self, cancel: &CancelToken) -> Result<Arc<Box<dyn Recognizer>>, TranscriptionError> {
        let mut state = self.lock();
        loop {
            match &*state {
                State::Loaded(model) => return Ok(Arc::clone(model)),
                State::Loading => {
                    if cancel.is_cancelled() {
                        return Err(TranscriptionError::Cancelled);
                    }
                    state = self
                        .changed
                        .wait_timeout(state, STOP_POLL)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
                State::Failed => {
                    if cancel.is_cancelled() {
                        return Err(TranscriptionError::Cancelled);
                    }
                    *state = State::Unloaded;
                    return Err(TranscriptionError::ModelUnavailable);
                }
                State::Unloaded | State::Standby => {
                    if cancel.is_cancelled() {
                        return Err(TranscriptionError::Cancelled);
                    }
                    let from = match *state {
                        State::Standby => IdleState::Standby,
                        _ => IdleState::Unloaded,
                    };
                    *state = State::Loading;
                    drop(state);
                    return self.finish_load(from, cancel);
                }
            }
        }
    }

    fn preload(&self, cancel: &CancelToken) -> Result<LoadOutcome, TranscriptionError> {
        let mut state = self.lock();
        loop {
            match &*state {
                State::Loaded(_) | State::Standby => return Ok(LoadOutcome::Unchanged),
                State::Failed => {
                    if cancel.is_cancelled() {
                        return Err(TranscriptionError::Cancelled);
                    }
                    return Err(TranscriptionError::ModelUnavailable);
                }
                State::Loading => {
                    if cancel.is_cancelled() {
                        return Err(TranscriptionError::Cancelled);
                    }
                    state = self
                        .changed
                        .wait_timeout(state, STOP_POLL)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
                State::Unloaded => {
                    if cancel.is_cancelled() {
                        return Err(TranscriptionError::Cancelled);
                    }
                    *state = State::Loading;
                    drop(state);
                    self.finish_load(IdleState::Unloaded, cancel)?;
                    return Ok(LoadOutcome::Loaded);
                }
            }
        }
    }

    fn finish_load(
        &self,
        from: IdleState,
        cancel: &CancelToken,
    ) -> Result<Arc<Box<dyn Recognizer>>, TranscriptionError> {
        struct UnwindGuard<'a> {
            shared: &'a Shared,
            finished: bool,
        }

        impl Drop for UnwindGuard<'_> {
            fn drop(&mut self) {
                if !self.finished {
                    *self.shared.lock() = State::Failed;
                    self.shared.changed.notify_all();
                }
            }
        }

        let mut guard = UnwindGuard {
            shared: self,
            finished: false,
        };
        let built = catch_unwind(AssertUnwindSafe(|| (self.build)(cancel)))
            .unwrap_or(Err(TranscriptionError::LoadPanicked));
        let result = match built {
            Ok(model) => {
                let model = Arc::new(model);
                *self.lock() = State::Loaded(Arc::clone(&model));
                Ok(model)
            }
            // A stopped load says nothing about the model.
            Err(TranscriptionError::Cancelled) => {
                *self.lock() = from.into_state();
                Err(TranscriptionError::Cancelled)
            }
            Err(error) => {
                *self.lock() = State::Failed;
                Err(error)
            }
        };
        guard.finished = true;
        self.changed.notify_all();
        result
    }
}

impl Recognizer for ModelLoad {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        self.get(cancel)?.validate_language(language, cancel)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        self.get(cancel)?.recognize_with(samples, language, cancel)
    }

    fn open_stream(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        self.get(cancel)?.open_stream(language, cancel)
    }

    fn favor(&self, words: &FavoredWords, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        self.get(cancel)?.favor(words, cancel)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_refused_use_lets_the_next_use_load_again() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let model = ModelLoad::from_fn(move |_cancel| {
            if build_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(TranscriptionError::NoNativeStream)
            } else {
                Ok(())
            }
        });
        let loader = model.loader();

        assert!(matches!(
            model.get(&CancelToken::never()),
            Err(TranscriptionError::NoNativeStream)
        ));
        assert_eq!(loader.state(), LoadState::Failed);
        assert!(
            loader.load(&CancelToken::never()).is_err(),
            "the loader leaves a failure alone"
        );
        assert_eq!(loader.state(), LoadState::Failed);
        assert!(matches!(
            model.get(&CancelToken::never()),
            Err(TranscriptionError::ModelUnavailable)
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(loader.needs_load(), "the refusal leaves it unloaded");

        assert!(model.get(&CancelToken::never()).is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_caller_waiting_on_a_load_that_fails_does_not_load_again() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let (started, loading) = mpsc::sync_channel(1);
        let (fail, failing) = mpsc::sync_channel::<()>(1);
        let failing = std::sync::Mutex::new(failing);
        let model = Arc::new(ModelLoad::from_fn(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            started.send(()).ok();
            failing.lock().unwrap().recv().ok();
            Err(TranscriptionError::NoNativeStream)
        }));
        let loader = model.loader();
        let preloading = thread::spawn(move || loader.load(&CancelToken::never()));
        loading.recv().expect("the load should start");
        let waiting_model = Arc::clone(&model);
        let waiting = thread::spawn(move || waiting_model.get(&CancelToken::never()).map(|_| ()));
        thread::sleep(Duration::from_millis(50));

        fail.send(()).unwrap();

        assert!(preloading.join().unwrap().is_err());
        assert!(matches!(
            waiting.join().unwrap(),
            Err(TranscriptionError::ModelUnavailable)
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_refused_use_lets_the_loader_load_again() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let (started, loading) = mpsc::sync_channel(1);
        let (finish, finishing) = mpsc::sync_channel::<()>(1);
        let finishing = std::sync::Mutex::new(finishing);
        let model = ModelLoad::from_fn(move |_cancel| {
            if build_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(TranscriptionError::NoNativeStream);
            }
            started.send(()).ok();
            finishing.lock().unwrap().recv().ok();
            Ok(())
        });
        let loader = model.loader();
        assert!(loader.load(&CancelToken::never()).is_err());
        assert_eq!(loader.state(), LoadState::Failed);
        assert!(loader.check_usable().is_err());
        assert!(loader.needs_load());

        let reloading = loader.clone();
        let reload = thread::spawn(move || reloading.load(&CancelToken::never()));
        loading.recv().expect("the new load should start");

        assert_eq!(loader.state(), LoadState::Loading);
        finish.send(()).unwrap();
        reload.join().unwrap().unwrap();
        assert!(model.get(&CancelToken::never()).is_ok());
    }

    #[test]
    fn favored_words_load_the_model_once_and_reach_it() {
        struct Remembering(Arc<std::sync::Mutex<Vec<FavoredWords>>>);

        impl Recognizer for Remembering {
            fn validate_language(
                &self,
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                _samples: &[f32],
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                unreachable!("nothing is decoded")
            }

            fn favor(
                &self,
                words: &FavoredWords,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                self.0.lock().unwrap().push(words.clone());
                Ok(())
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let model = ModelLoad::new(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Remembering(Arc::clone(&record))))
        });
        let words = FavoredWords::new(["Qwen"]);

        model.favor(&words, &CancelToken::never()).unwrap();
        model
            .validate_language(&Language::Automatic, &CancelToken::never())
            .unwrap();

        assert_eq!(*seen.lock().unwrap(), [words]);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_preload_loads_the_model_the_next_caller_uses() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let model = ModelLoad::from_fn(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let loader = model.loader();

        thread::spawn(move || loader.load(&CancelToken::never()))
            .join()
            .expect("the preload should finish")
            .expect("the preload should load");

        assert!(model.get(&CancelToken::never()).is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stopped_first_load_still_needs_one() {
        let (started, loading) = mpsc::sync_channel(1);
        let model = Arc::new(ModelLoad::from_fn(move |cancel| {
            started.send(()).expect("the test should be listening");
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::Cancelled)
        }));
        let request = CancelToken::new();
        let waiting_request = request.clone();
        let waiting_model = Arc::clone(&model);
        let waiting = thread::spawn(move || waiting_model.get(&waiting_request).map(|_| ()));
        loading.recv().expect("the load should start");

        request.cancel();
        let outcome = waiting.join().expect("the caller should finish");

        assert!(matches!(outcome, Err(TranscriptionError::Cancelled)));
        assert_eq!(model.loader().state(), LoadState::Unloaded);
        assert!(model.loader().needs_load());
    }

    #[test]
    fn unloading_drops_the_model_outside_the_lock_and_next_use_reloads() {
        struct DropCheck {
            dropped: Arc<AtomicBool>,
            saw_standby_on_drop: Arc<AtomicBool>,
            loader: Arc<Mutex<Option<ModelLoader>>>,
        }

        impl Recognizer for DropCheck {
            fn validate_language(
                &self,
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                _samples: &[f32],
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                unreachable!("not decoded")
            }
        }

        impl Drop for DropCheck {
            fn drop(&mut self) {
                if let Some(loader) = self.loader.lock().unwrap().as_ref() {
                    // Reading state inside Drop would deadlock if unload held the lock.
                    self.saw_standby_on_drop
                        .store(loader.state() == LoadState::Standby, Ordering::SeqCst);
                }
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let dropped = Arc::new(AtomicBool::new(false));
        let saw_standby_on_drop = Arc::new(AtomicBool::new(false));
        let loader_slot = Arc::new(Mutex::new(None));
        let drop_flag = Arc::clone(&dropped);
        let drop_state = Arc::clone(&saw_standby_on_drop);
        let drop_loader = Arc::clone(&loader_slot);
        let model = ModelLoad::new(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(DropCheck {
                dropped: Arc::clone(&drop_flag),
                saw_standby_on_drop: Arc::clone(&drop_state),
                loader: Arc::clone(&drop_loader),
            }))
        });
        let loader = model.loader();
        *loader_slot.lock().unwrap() = Some(loader.clone());

        assert_eq!(loader.unload(), UnloadOutcome::Unchanged);
        assert_eq!(
            loader.load(&CancelToken::never()).unwrap(),
            LoadOutcome::Loaded
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        assert_eq!(loader.unload(), UnloadOutcome::Unloaded);
        assert!(dropped.load(Ordering::SeqCst));
        assert!(saw_standby_on_drop.load(Ordering::SeqCst));
        loader_slot.lock().unwrap().take();
        assert_eq!(loader.state(), LoadState::Standby);
        assert!(!loader.needs_load());
        assert!(loader.check_usable().is_ok());
        assert_eq!(loader.unload(), UnloadOutcome::Unchanged);
        assert_eq!(
            loader.load(&CancelToken::never()).unwrap(),
            LoadOutcome::Unchanged
        );

        let _reloaded = model.get(&CancelToken::never()).unwrap();
        assert_eq!(loader.state(), LoadState::Loaded);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_cancelled_wake_from_standby_returns_to_standby() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let (started, loading) = mpsc::sync_channel(1);
        let model = Arc::new(ModelLoad::from_fn(move |cancel| {
            if build_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(());
            }
            started.send(()).expect("the test should be listening");
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::Cancelled)
        }));
        let loader = model.loader();
        loader.load(&CancelToken::never()).unwrap();
        assert_eq!(loader.unload(), UnloadOutcome::Unloaded);

        let request = CancelToken::new();
        let waiting_request = request.clone();
        let waiting_model = Arc::clone(&model);
        let waiting = thread::spawn(move || waiting_model.get(&waiting_request).map(|_| ()));
        loading.recv().expect("the load should start");

        assert_eq!(loader.state(), LoadState::Loading);
        request.cancel();

        assert!(matches!(
            waiting.join().unwrap(),
            Err(TranscriptionError::Cancelled)
        ));
        assert_eq!(loader.state(), LoadState::Standby);
        assert!(!loader.needs_load());
    }

    #[test]
    fn a_preload_waiting_on_a_cancelled_standby_wake_leaves_it_in_standby() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let (started, loading) = mpsc::sync_channel(1);
        let model = Arc::new(ModelLoad::from_fn(move |cancel| {
            if build_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(());
            }
            started.send(()).ok();
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::Cancelled)
        }));
        let loader = model.loader();
        loader.load(&CancelToken::never()).unwrap();
        assert_eq!(loader.unload(), UnloadOutcome::Unloaded);

        let press_cancel = CancelToken::new();
        let waking_cancel = press_cancel.clone();
        let waking_model = Arc::clone(&model);
        let waking = thread::spawn(move || waking_model.get(&waking_cancel).map(|_| ()));
        loading.recv().expect("the press wake should start");

        let preloading = loader.clone();
        let preload = thread::spawn(move || preloading.load(&CancelToken::never()));
        thread::sleep(Duration::from_millis(30));

        press_cancel.cancel();

        assert!(matches!(
            waking.join().unwrap(),
            Err(TranscriptionError::Cancelled)
        ));
        assert_eq!(preload.join().unwrap().unwrap(), LoadOutcome::Unchanged);
        assert_eq!(loader.state(), LoadState::Standby);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}
