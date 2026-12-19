//! A recognition model's load: what starts it, and where it stands.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use aria_kit::cancel::CancelToken;
use aria_kit::primitives::slot::Slot;
use aria_kit::transcription::{
    ChunkStream, FavoredWords, Hypothesis, Language, Recognizer, TranscriptionError,
};

type Build<E> = dyn Fn(&CancelToken) -> Result<E, TranscriptionError> + Send + Sync;

type Run = dyn Fn(&CancelToken) -> Result<LoadOutcome, TranscriptionError> + Send + Sync;

/// Where a model's load stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadState {
    Unloaded,
    Loading,
    Loaded,
    Standby,
    Failed,
}

impl LoadState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Loading,
            2 => Self::Loaded,
            3 => Self::Standby,
            4 => Self::Failed,
            _ => Self::Unloaded,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadOutcome {
    Loaded,
    Unchanged,
}

/// Where the load stands, shared by the model and its loader.
struct Status {
    state: AtomicU8,
}

impl Status {
    fn new(state: LoadState) -> Self {
        Self {
            state: AtomicU8::new(state as u8),
        }
    }
    fn state(&self) -> LoadState {
        LoadState::from_u8(self.state.load(Ordering::Acquire))
    }

    fn set(&self, state: LoadState) -> LoadState {
        LoadState::from_u8(self.state.swap(state as u8, Ordering::AcqRel))
    }

    /// Refuses a use once the last load failed. The refusal leaves the model
    /// unloaded, so the next use or the loader's owner loads it again.
    fn check_usable(&self) -> Result<(), TranscriptionError> {
        let failed = LoadState::Failed as u8;
        let unloaded = LoadState::Unloaded as u8;
        match self
            .state
            .compare_exchange(failed, unloaded, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Err(TranscriptionError::ModelUnavailable),
            Err(_) => Ok(()),
        }
    }
}

/// A model's load, without the model's type: it loads the model ahead of the
/// first press, and says where the load stands.
#[derive(Clone)]
pub(super) struct ModelLoader {
    run: Arc<Run>,
    status: Arc<Status>,
}

impl ModelLoader {
    /// Loads the model, or waits on the load already running. A failed model
    /// stays failed until a use is refused. Once the model is in, it returns
    /// at once, so a stopped load can simply run again.
    pub(super) fn load(&self, cancel: &CancelToken) -> Result<LoadOutcome, TranscriptionError> {
        (self.run)(cancel)
    }

    pub(super) fn state(&self) -> LoadState {
        self.status.state()
    }

    /// Refuses a press once the last load failed, as a call on the model
    /// does.
    pub(super) fn check_usable(&self) -> Result<(), TranscriptionError> {
        self.status.check_usable()
    }

    /// Whether the model waits for a load nobody has started: before the
    /// first, after a refused use, or after a stopped first load.
    pub(super) fn needs_load(&self) -> bool {
        self.status.state() == LoadState::Unloaded
    }

    #[cfg(test)]
    pub(super) fn from_fn(
        run: impl Fn(&CancelToken) -> Result<(), TranscriptionError> + Send + Sync + 'static,
    ) -> Self {
        ModelLoad::new(run).loader()
    }
}

/// A model that loads on its loader or on the first call that needs it,
/// whichever comes first. After a failed load, a call returns
/// `ModelUnavailable` instead of loading again, so a press never waits on a
/// load that already failed. The refusal leaves it unloaded, so the next
/// call loads it.
pub(super) struct ModelLoad<E> {
    shared: Arc<Shared<E>>,
}

struct Shared<E> {
    build: Box<Build<E>>,
    model: Slot<E>,
    /// Shared with the loader, which reports it.
    status: Arc<Status>,
}

impl<E> ModelLoad<E> {
    pub(super) fn new(
        build: impl Fn(&CancelToken) -> Result<E, TranscriptionError> + Send + Sync + 'static,
    ) -> Self {
        Self::with_state(LoadState::Unloaded, build)
    }

    pub(super) fn standby(
        build: impl Fn(&CancelToken) -> Result<E, TranscriptionError> + Send + Sync + 'static,
    ) -> Self {
        Self::with_state(LoadState::Standby, build)
    }

    fn with_state(
        state: LoadState,
        build: impl Fn(&CancelToken) -> Result<E, TranscriptionError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                build: Box::new(build),
                model: Slot::empty(),
                status: Arc::new(Status::new(state)),
            }),
        }
    }

    pub(super) fn loader(&self) -> ModelLoader
    where
        E: Send + Sync + 'static,
    {
        let model = Arc::clone(&self.shared);
        ModelLoader {
            status: Arc::clone(&self.shared.status),
            run: Arc::new(move |cancel: &CancelToken| model.preload(cancel)),
        }
    }

    fn get(&self, cancel: &CancelToken) -> Result<&E, TranscriptionError> {
        self.shared.get(cancel)
    }
}

impl<E> Shared<E> {
    /// Starts and ends a load within the slot's turn, so the state and the
    /// slot agree for every caller that reads both.
    fn get(&self, cancel: &CancelToken) -> Result<&E, TranscriptionError> {
        // A press's own cancel and deadline still end its wait on a load.
        let stopped = || {
            cancel
                .is_cancelled()
                .then_some(TranscriptionError::Cancelled)
        };
        self.model.get_or_try_init_unless(stopped, || {
            if cancel.is_cancelled() {
                return Err(TranscriptionError::Cancelled);
            }
            // Read under the slot's turn, so a press woken by a load that
            // just failed sees it.
            self.status.check_usable()?;
            self.build_under_turn(cancel)
        })
    }

    fn preload(&self, cancel: &CancelToken) -> Result<LoadOutcome, TranscriptionError> {
        enum Preload {
            Standby,
            Failed(TranscriptionError),
        }
        if self.model.get().is_some() {
            return Ok(LoadOutcome::Unchanged);
        }
        let stopped = || {
            cancel
                .is_cancelled()
                .then_some(Preload::Failed(TranscriptionError::Cancelled))
        };
        let mut loaded = false;
        match self.model.get_or_try_init_unless(stopped, || {
            if cancel.is_cancelled() {
                return Err(Preload::Failed(TranscriptionError::Cancelled));
            }
            match self.status.state() {
                LoadState::Failed => Err(Preload::Failed(TranscriptionError::ModelUnavailable)),
                LoadState::Standby => Err(Preload::Standby),
                LoadState::Unloaded | LoadState::Loading | LoadState::Loaded => {
                    let built = self.build_under_turn(cancel).map_err(Preload::Failed)?;
                    loaded = true;
                    Ok(built)
                }
            }
        }) {
            Ok(_) if loaded => Ok(LoadOutcome::Loaded),
            Ok(_) | Err(Preload::Standby) => Ok(LoadOutcome::Unchanged),
            Err(Preload::Failed(error)) => Err(error),
        }
    }

    fn build_under_turn(&self, cancel: &CancelToken) -> Result<E, TranscriptionError> {
        // A press made while this load runs records and waits on it.
        let before = self.status.set(LoadState::Loading);
        let built = catch_unwind(AssertUnwindSafe(|| (self.build)(cancel)))
            .unwrap_or(Err(TranscriptionError::LoadPanicked));
        self.status.set(match &built {
            Ok(_) => LoadState::Loaded,
            // A stopped load says nothing about the model.
            Err(TranscriptionError::Cancelled) => before,
            Err(_) => LoadState::Failed,
        });
        built
    }
}

impl<E: Recognizer> Recognizer for ModelLoad<E> {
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_refused_use_lets_the_next_use_load_again() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let model = ModelLoad::new(move |_cancel| {
            if build_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(TranscriptionError::NoNativeStream)
            } else {
                Ok(42_u32)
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

        assert_eq!(*model.get(&CancelToken::never()).unwrap(), 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_caller_waiting_on_a_load_that_fails_does_not_load_again() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let (started, loading) = mpsc::sync_channel(1);
        let (fail, failing) = mpsc::sync_channel::<()>(1);
        let failing = std::sync::Mutex::new(failing);
        let model = Arc::new(ModelLoad::<u32>::new(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            started.send(()).ok();
            failing.lock().unwrap().recv().ok();
            Err(TranscriptionError::NoNativeStream)
        }));
        let loader = model.loader();
        let preloading = thread::spawn(move || loader.load(&CancelToken::never()));
        loading.recv().expect("the load should start");
        let waiting_model = Arc::clone(&model);
        let waiting = thread::spawn(move || waiting_model.get(&CancelToken::never()).copied());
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
        let model = ModelLoad::<u32>::new(move |_cancel| {
            if build_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(TranscriptionError::NoNativeStream);
            }
            started.send(()).ok();
            finishing.lock().unwrap().recv().ok();
            Ok(5)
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
        assert_eq!(*model.get(&CancelToken::never()).unwrap(), 5);
    }

    #[test]
    fn favored_words_load_the_model_once_and_reach_it() {
        #[derive(Default)]
        struct Remembering(std::sync::Mutex<Vec<FavoredWords>>);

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
        let model = ModelLoad::new(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(Remembering::default())
        });
        let words = FavoredWords::new(["Qwen"]);

        model.favor(&words, &CancelToken::never()).unwrap();
        model
            .validate_language(&Language::Automatic, &CancelToken::never())
            .unwrap();

        let loaded = model.get(&CancelToken::never()).unwrap();
        assert_eq!(*loaded.0.lock().unwrap(), [words]);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_preload_loads_the_model_the_next_caller_uses() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let model = ModelLoad::new(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(7_u32)
        });
        let loader = model.loader();

        thread::spawn(move || loader.load(&CancelToken::never()))
            .join()
            .expect("the preload should finish")
            .expect("the preload should load");

        assert_eq!(*model.get(&CancelToken::never()).unwrap(), 7);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stopped_first_load_still_needs_one() {
        let (started, loading) = mpsc::sync_channel(1);
        let model = Arc::new(ModelLoad::<u32>::new(move |cancel| {
            started.send(()).expect("the test should be listening");
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::Cancelled)
        }));
        let request = CancelToken::new();
        let waiting_request = request.clone();
        let waiting_model = Arc::clone(&model);
        let waiting = thread::spawn(move || waiting_model.get(&waiting_request).copied());
        loading.recv().expect("the load should start");

        request.cancel();
        let outcome = waiting.join().expect("the caller should finish");

        assert!(matches!(outcome, Err(TranscriptionError::Cancelled)));
        assert_eq!(model.loader().state(), LoadState::Unloaded);
        assert!(model.loader().needs_load());
    }

    #[test]
    fn standby_loads_on_first_use_without_needing_eager_load() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let model = ModelLoad::standby(move |_cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(9_u32)
        });
        let loader = model.loader();

        assert_eq!(loader.state(), LoadState::Standby);
        assert!(!loader.needs_load());
        assert!(loader.check_usable().is_ok());

        assert_eq!(*model.get(&CancelToken::never()).unwrap(), 9);
        assert_eq!(loader.state(), LoadState::Loaded);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_cancelled_wake_from_standby_returns_to_standby() {
        let (started, loading) = mpsc::sync_channel(1);
        let model = Arc::new(ModelLoad::<u32>::standby(move |cancel| {
            started.send(()).expect("the test should be listening");
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::Cancelled)
        }));
        let request = CancelToken::new();
        let waiting_request = request.clone();
        let waiting_model = Arc::clone(&model);
        let waiting = thread::spawn(move || waiting_model.get(&waiting_request).copied());
        loading.recv().expect("the load should start");

        assert_eq!(model.loader().state(), LoadState::Loading);
        request.cancel();

        assert!(matches!(
            waiting.join().unwrap(),
            Err(TranscriptionError::Cancelled)
        ));
        assert_eq!(model.loader().state(), LoadState::Standby);
        assert!(!model.loader().needs_load());
    }

    #[test]
    fn a_preload_waiting_on_a_cancelled_standby_wake_leaves_it_in_standby() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let build_attempts = Arc::clone(&attempts);
        let (started, loading) = mpsc::sync_channel(1);
        let model = Arc::new(ModelLoad::<u32>::standby(move |cancel| {
            build_attempts.fetch_add(1, Ordering::SeqCst);
            started.send(()).ok();
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::Cancelled)
        }));
        let loader = model.loader();
        let press_cancel = CancelToken::new();
        let waking_cancel = press_cancel.clone();
        let waking_model = Arc::clone(&model);
        let waking = thread::spawn(move || waking_model.get(&waking_cancel).copied());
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
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
