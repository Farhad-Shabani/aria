//! Swaps dictation's speech model when the settings name another, or the
//! server pairing changes, without a restart, and unloads an idle local model
//! into standby while the microphone is free. A swap waits for any recording
//! to finish, and the old model drops before the new one loads, so memory
//! never holds both. Health mirrors where the current model stands, staying
//! serving while in standby.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_primitives::error_chain;
use aria_settings::{SettingsCache, SettingsStore};
use aria_voice::config::{PairingId, SttBackend, SttConfig};
use aria_voice::dictation::DictationError;
use aria_voice::microphone::Gate;
use tokio_util::sync::CancellationToken;
use tonic_health::ServingStatus;
use tonic_health::server::HealthReporter;

use super::super::DaemonLifetime;
use super::super::config::auto_device;
use super::super::inference::pairing_id;
use super::super::tasks::Supervised;
use super::assembly::{BuildEngine, Built, DictationEngine, EngineParts, EngineSlot, ModelState};
use crate::ipc::DICTATION_HEALTH_SERVICE;

/// Pairing writes client.json without touching the settings, and a press
/// changes where the model stands, so neither says it changed.
const POLL: Duration = Duration::from_secs(1);

const IDLE_UNLOAD_AFTER: Duration = Duration::from_secs(10 * 60);

type BuildStandby = Arc<dyn Fn(&SttConfig) -> Result<Built, DictationError> + Send + Sync>;

pub(in crate::daemon) struct EngineFollower {
    slot: EngineSlot,
    build: BuildEngine,
    build_standby: BuildStandby,
    microphone: Arc<Gate>,
    cache: Arc<SettingsCache>,
    home: PathBuf,
    /// Mirrors where the current engine's model stands.
    health: HealthReporter,
}

impl Supervised for EngineFollower {
    async fn run(self, shutdown: CancellationToken) {
        let mut status = self.cache.status();
        let mut poll = tokio::time::interval(POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let follower = Arc::new(self);
        let mut published = None;
        // The first pass runs before any wait, since a change made before
        // this task started has no event of its own.
        loop {
            // A newer settings change stops a swap waiting on a recording.
            let watching = status.clone();
            let shutting_down = shutdown.clone();
            let stop = CancelToken::from_fn(move || {
                shutting_down.is_cancelled() || watching.has_changed().unwrap_or(true)
            });
            // A load stops only for shutdown or a change to another model: a
            // stopped load throws away what it read.
            let watching = status.clone();
            let shutting_down = shutdown.clone();
            let checking = Arc::clone(&follower);
            let loading = CancelToken::from_fn(move || {
                shutting_down.is_cancelled()
                    || (watching.has_changed().unwrap_or(true) && checking.names_another_model())
            });
            let following = Arc::clone(&follower);
            let pass = tokio::task::spawn_blocking(move || following.follow(&stop, &loading));
            tokio::pin!(pass);
            // Health follows the model while the pass loads it. A model can
            // load past its cancel, so shutdown leaves the pass to finish on
            // its own thread rather than wait for it.
            let joined = loop {
                tokio::select! {
                    joined = &mut pass => break joined,
                    () = shutdown.cancelled() => return,
                    _ = poll.tick() => follower.publish(&mut published).await,
                }
            };
            if joined.is_err() {
                tracing::error!("the speech model swap panicked; the current model stays");
            }
            follower.publish(&mut published).await;
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    changed = status.changed() => {
                        if changed.is_err() { return }
                        break;
                    }
                    _ = poll.tick() => {
                        follower.publish(&mut published).await;
                        let following = Arc::clone(&follower);
                        let due = tokio::task::spawn_blocking(move || {
                            following.unload_if_idle(Instant::now());
                            following.is_due()
                        });
                        if due.await.unwrap_or(false) { break }
                    }
                }
            }
        }
    }
}

impl EngineFollower {
    pub(super) fn new(
        slot: EngineSlot,
        parts: EngineParts,
        microphone: Arc<Gate>,
        cache: Arc<SettingsCache>,
        home: PathBuf,
        health: HealthReporter,
    ) -> Self {
        let parts = Arc::new(parts);
        let build_parts = Arc::clone(&parts);
        let build: BuildEngine = Arc::new(move |backend| build_parts.engine(backend));
        let build_standby: BuildStandby = Arc::new(move |config| parts.standby_engine(config));
        Self {
            slot,
            build,
            build_standby,
            microphone,
            cache,
            home,
            health,
        }
    }

    /// Registers where the model stands before the daemon serves, so a
    /// health check never finds the status missing.
    pub(in crate::daemon) async fn announce(&self) {
        self.health
            .set_service_status(DICTATION_HEALTH_SERVICE, self.serving_status())
            .await;
    }

    /// Publishes where the current model stands, when that changed.
    async fn publish(&self, published: &mut Option<ServingStatus>) {
        let status = self.serving_status();
        if *published == Some(status) {
            return;
        }
        self.health
            .set_service_status(DICTATION_HEALTH_SERVICE, status)
            .await;
        *published = Some(status);
    }

    fn serving_status(&self) -> ServingStatus {
        match self.slot.current().model_state() {
            ModelState::Loading => ServingStatus::Unknown,
            ModelState::Ready | ModelState::Standby => ServingStatus::Serving,
            ModelState::Unbuilt | ModelState::Failed => ServingStatus::NotServing,
        }
    }

    fn configured_backend(&self, pairing: Option<PairingId>) -> SttBackend {
        // Only a persistent daemon follows the settings.
        let auto = auto_device(DaemonLifetime::Persistent);
        SttBackend::load(&self.cache.effective(), &self.home, pairing, auto)
    }

    fn target_backend(&self, pairing: Option<PairingId>) -> SttBackend {
        aria_voice::stt::resolve_backend_fallback(self.configured_backend(pairing), &self.home)
    }

    fn follow(&self, stop: &CancelToken, loading: &CancelToken) {
        let target = self.target_backend(pairing_id(&self.home));
        settle(
            &self.slot,
            &self.microphone,
            target,
            &self.build,
            stop,
            loading,
        );
        if stop.is_cancelled() || self.slot.current().model_state() != ModelState::Ready {
            return;
        }
        // Owner-only is a live setting, so its first press after turning it
        // on would otherwise wait on the voice models.
        let owner_only = SettingsStore::new(Arc::clone(&self.cache))
            .snapshot()
            .is_ok_and(|snapshot| snapshot.settings.own_voice_only);
        if owner_only {
            self.slot.current().preload_voices();
        }
    }

    fn is_due(&self) -> bool {
        self.moved() || self.slot.current().needs_load()
    }

    /// Whether the settings now name another engine than the current one.
    /// Reads no pairing: only a local engine loads a model, and a pairing
    /// only names a server.
    fn names_another_model(&self) -> bool {
        self.target_backend(None) != self.slot.current().backend
    }

    fn moved(&self) -> bool {
        let current = self.slot.current();
        match &current.backend {
            SttBackend::Server(pairing) => *pairing != pairing_id(&self.home),
            SttBackend::Local(_) => aria_voice::stt::parakeet_upgrade_ready(
                &current.backend,
                &self.configured_backend(None),
                &self.home,
            ),
        }
    }

    fn unload_if_idle(&self, now: Instant) {
        let current = self.slot.current();
        if current
            .idle_duration(now)
            .is_none_or(|elapsed| elapsed < IDLE_UNLOAD_AFTER)
        {
            return;
        }
        let SttBackend::Local(config) = &current.backend else {
            return;
        };
        let config = config.clone();
        let backend = current.backend.clone();
        let name = current.name();
        // Holding it past the swap would keep the old model in memory.
        drop(current);
        let standby = match (self.build_standby)(&config) {
            Ok(built) => DictationEngine::new(backend.clone(), built),
            Err(error) => {
                // Back off for another idle window instead of retrying on every poll tick.
                self.slot.current().touch_activity();
                tracing::warn!(
                    engine = name,
                    error = %error_chain(&error),
                    "couldn't prepare standby speech model; keeping the loaded one"
                );
                return;
            }
        };
        let Some(claim) = self.microphone.try_admit_engine_swap() else {
            return;
        };
        let current = self.slot.current();
        let Some(elapsed) = current.idle_duration(now) else {
            return;
        };
        if current.backend != backend || elapsed < IDLE_UNLOAD_AFTER {
            return;
        }
        // Holding it past the swap would keep the old model in memory.
        drop(current);
        self.slot.replace(standby, &claim);
        drop(claim);
        tracing::info!(
            engine = name,
            idle_secs = elapsed.as_secs(),
            "speech model unloaded after idle"
        );
    }
}

/// Swaps the engine when the target differs, then loads its model. `stop`
/// ends a swap still waiting on a recording, `loading` the load: on
/// shutdown, or once the settings name another model.
fn settle(
    slot: &EngineSlot,
    microphone: &Arc<Gate>,
    target: SttBackend,
    build: &BuildEngine,
    stop: &CancelToken,
    loading: &CancelToken,
) {
    let current = slot.current();
    if current.backend == target {
        load_model(&current, loading);
        return;
    }
    let previous = current.name();
    // Holding it past the swap would keep the old model in memory.
    drop(current);
    let (engine, built) = match build(&target) {
        Ok(built) => (DictationEngine::new(target, built), true),
        Err(error) => {
            tracing::warn!(
                engine = target.backend_name(),
                error = %error_chain(&error),
                "the chosen speech model can't be set up; the next press builds it again"
            );
            (DictationEngine::unbuilt(target, Arc::clone(build)), false)
        }
    };
    let name = engine.name();
    let Some(claim) = microphone.admit_engine_swap(stop) else {
        return;
    };
    slot.replace(engine, &claim);
    drop(claim);
    tracing::info!(engine = name, previous, "speech model switched");
    // A build that just failed would fail the same way again now.
    if built {
        load_model(&slot.current(), loading);
    }
}

fn load_model(engine: &DictationEngine, stop: &CancelToken) {
    match engine.load_model(stop) {
        // A failed model waits for a refused press, and its failure was
        // already logged.
        Ok(()) | Err(DictationError::Cancelled | DictationError::SpeechModelUnavailable) => {}
        Err(error) => tracing::warn!(
            engine = engine.name(),
            error = %error_chain(&error),
            "the speech model isn't ready; the next press starts loading it again"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use aria_kit::audio::RecordingReader;
    use aria_kit::transcription::{Hypothesis, Language, Recognizer};
    use aria_voice::config::PairingId;
    use aria_voice::dictation::{
        Cleanup, DictationEventEmitter, DictationExecutor, DictationResult, DictationSettings,
        Executed, ExecutionControl, PressAudio, Transcribed,
    };
    use aria_voice::stt::TranscriptionError;
    use tonic_health::pb::health_check_response::ServingStatus as Status;

    use super::super::assembly::tests::{fails_once, local, named, press, voice_preloads};
    use super::super::model_load::{ModelLoad, ModelLoader};
    use super::*;

    fn server(id: u8) -> SttBackend {
        SttBackend::Server(Some(PairingId::new([id; 32])))
    }

    fn building(
        name: &'static str,
        old_dropped: Arc<AtomicBool>,
    ) -> (BuildEngine, Arc<AtomicBool>) {
        let loaded_after_drop = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&loaded_after_drop);
        let build: BuildEngine = Arc::new(move |_: &SttBackend| {
            let (executor, _) = named(name);
            let old_dropped = Arc::clone(&old_dropped);
            let seen = Arc::clone(&seen);
            let loader = ModelLoader::from_fn(move |_| {
                seen.store(old_dropped.load(Ordering::SeqCst), Ordering::SeqCst);
                Ok(())
            });
            Ok(Built::of(name, executor).with_loader(loader))
        });
        (build, loaded_after_drop)
    }

    /// Builds an engine named for its backend, with no model of its own.
    fn by_backend() -> BuildEngine {
        Arc::new(|backend: &SttBackend| {
            let (executor, _) = named(backend.backend_name());
            Ok(Built::of(backend.backend_name(), executor))
        })
    }

    /// A model whose loads fail until `failing` turns false.
    fn flaky_model(failing: &Arc<AtomicBool>) -> ModelLoad<u32> {
        let fails = Arc::clone(failing);
        ModelLoad::new(move |_cancel| {
            if fails.load(Ordering::SeqCst) {
                Err(TranscriptionError::NoNativeStream)
            } else {
                Ok(1)
            }
        })
    }

    fn settings_file(home: &std::path::Path, contents: &str) -> Arc<SettingsCache> {
        let path = aria_settings::default_path(home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        Arc::new(SettingsCache::open(path, home.to_path_buf()).unwrap())
    }

    fn target(cache: &SettingsCache, home: &std::path::Path) -> SttBackend {
        SttBackend::load(
            &cache.effective(),
            home,
            None,
            auto_device(DaemonLifetime::Persistent),
        )
    }

    fn follower(
        slot: &EngineSlot,
        build: BuildEngine,
        cache: Arc<SettingsCache>,
        home: &std::path::Path,
        health: HealthReporter,
    ) -> EngineFollower {
        let (build_standby, _) = standby_builder();
        EngineFollower {
            slot: slot.clone(),
            build,
            build_standby,
            microphone: Gate::new(),
            cache,
            home: home.to_path_buf(),
            health,
        }
    }

    fn settle_now(slot: &EngineSlot, target: SttBackend, build: &BuildEngine) {
        settle(
            slot,
            &Gate::new(),
            target,
            build,
            &CancelToken::never(),
            &CancelToken::never(),
        );
    }

    async fn until_pressed(slot: &EngineSlot, name: &str) {
        for _ in 0..500 {
            if press(slot).is_ok_and(|heard| heard == name) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("dictation never moved to {name}");
    }

    fn health_service() -> (HealthReporter, tonic_health::server::HealthService) {
        let (health, _) = tonic_health::server::health_reporter();
        let service = tonic_health::server::HealthService::from_health_reporter(health.clone());
        (health, service)
    }

    async fn dictation_health(service: &tonic_health::server::HealthService) -> Status {
        use tonic_health::pb::health_server::Health;
        service
            .check(tonic::Request::new(tonic_health::pb::HealthCheckRequest {
                service: DICTATION_HEALTH_SERVICE.to_owned(),
            }))
            .await
            .expect("the health check should answer")
            .into_inner()
            .status()
    }

    async fn until_health(service: &tonic_health::server::HealthService, expected: Status) {
        for _ in 0..300 {
            if dictation_health(service).await == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("health never read {expected:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_follower_swaps_before_any_change_and_again_on_each_one() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nbackend = \"whisper-candle\"\n");
        let (old, _) = named("old");
        let slot = EngineSlot::of("old", old);
        let follower = follower(
            &slot,
            by_backend(),
            Arc::clone(&cache),
            home.path(),
            tonic_health::server::health_reporter().0,
        );
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(follower.run(shutdown.clone()));

        until_pressed(&slot, "whisper-candle").await;
        cache
            .modify(None, |_| {
                let mut patch = aria_settings::Patch::new();
                patch.set(aria_settings::Key::SttBackend, "parakeet");
                Ok::<_, aria_settings::SettingsError>(patch)
            })
            .unwrap();
        until_pressed(&slot, "parakeet").await;

        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_pairing_rebuilds_the_server_engine_without_a_settings_change() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nruns_on = \"server\"\n");
        crate::daemon::inference::pair_server_for_tests(home.path(), "https://a.test:9851");
        let (old, _) = named("local");
        let slot = EngineSlot::of("local", old);
        let builds = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&builds);
        let build: BuildEngine = Arc::new(move |_: &SttBackend| {
            let name =
                ["first pairing", "second pairing"][counted.fetch_add(1, Ordering::SeqCst).min(1)];
            let (executor, _) = named(name);
            Ok(Built::of(name, executor))
        });
        let follower = follower(
            &slot,
            build,
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(follower.run(shutdown.clone()));

        until_pressed(&slot, "first pairing").await;
        crate::daemon::inference::pair_server_for_tests(home.path(), "https://b.test:9851");
        until_pressed(&slot, "second pairing").await;

        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_change_to_another_model_stops_a_load() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nbackend = \"whisper-candle\"\n");
        let stopped = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&stopped);
        // Fails on its own after a while, so a load nothing stops can't hang
        // the test.
        let loader = ModelLoader::from_fn(move |cancel| {
            for _ in 0..400 {
                if cancel.is_cancelled() {
                    seen.store(true, Ordering::SeqCst);
                    return Err(TranscriptionError::Cancelled);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::NoNativeStream)
        });
        let (current, _) = named("whisper-candle");
        let slot = EngineSlot::new(
            DictationEngine::built("whisper-candle", target(&cache, home.path()), current)
                .with_loader(loader),
        );
        let follower = follower(
            &slot,
            by_backend(),
            Arc::clone(&cache),
            home.path(),
            tonic_health::server::health_reporter().0,
        );
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(follower.run(shutdown.clone()));
        let set = |key, value: &str| {
            cache
                .modify(None, |_| {
                    let mut patch = aria_settings::Patch::new();
                    patch.set(key, value);
                    Ok::<_, aria_settings::SettingsError>(patch)
                })
                .unwrap();
        };

        set(aria_settings::Key::SttLanguage, "fr");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !stopped.load(Ordering::SeqCst),
            "another language keeps the load"
        );

        set(aria_settings::Key::SttBackend, "parakeet");
        until_pressed(&slot, "parakeet").await;
        assert!(stopped.load(Ordering::SeqCst));

        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_does_not_wait_for_a_load_that_ignores_its_cancel() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "");
        let (started, loading) = std::sync::mpsc::sync_channel(1);
        let (finish, finishing) = std::sync::mpsc::sync_channel::<()>(1);
        let finishing = std::sync::Mutex::new(finishing);
        let loader = ModelLoader::from_fn(move |_cancel| {
            started.send(()).ok();
            finishing.lock().unwrap().recv().ok();
            Ok(())
        });
        let (executor, _) = named("current");
        let slot = EngineSlot::new(
            DictationEngine::built("current", target(&cache, home.path()), executor)
                .with_loader(loader),
        );
        let follower = follower(
            &slot,
            by_backend(),
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(follower.run(shutdown.clone()));
        tokio::task::spawn_blocking(move || loading.recv())
            .await
            .unwrap()
            .expect("the load starts");

        shutdown.cancel();

        let stopped = tokio::time::timeout(Duration::from_secs(1), task).await;
        finish.send(()).unwrap();
        assert!(stopped.is_ok(), "the follower stops while the load runs on");
    }

    #[test]
    fn a_swap_waits_for_the_recording_and_drops_the_old_model_before_loading() {
        let (old, old_dropped) = named("old");
        let slot = EngineSlot::of("old", old);
        let (build, loaded_after_drop) = building("new", Arc::clone(&old_dropped));
        let microphone = Gate::new();
        let recording = microphone.admit_enrollment().unwrap();

        thread::scope(|scope| {
            let settling = scope.spawn(|| {
                settle(
                    &slot,
                    &microphone,
                    local("/new"),
                    &build,
                    &CancelToken::never(),
                    &CancelToken::never(),
                );
            });
            thread::sleep(Duration::from_millis(50));
            assert!(!settling.is_finished(), "the swap waits for the recording");
            assert_eq!(press(&slot).unwrap(), "old");
            drop(recording);
            settling.join().unwrap();
        });

        assert!(loaded_after_drop.load(Ordering::SeqCst));
        assert_eq!(slot.current().model_state(), ModelState::Ready);
        assert_eq!(press(&slot).unwrap(), "new");
    }

    #[test]
    fn a_stopped_swap_keeps_the_current_engine() {
        let (old, old_dropped) = named("old");
        let slot = EngineSlot::of("old", old);
        let (build, _) = building("new", Arc::clone(&old_dropped));
        let microphone = Gate::new();
        let _recording = microphone.admit_enrollment().unwrap();
        let stop = CancelToken::new();
        stop.cancel();

        settle(
            &slot,
            &microphone,
            local("/new"),
            &build,
            &stop,
            &CancelToken::never(),
        );

        assert!(!old_dropped.load(Ordering::SeqCst));
        assert_eq!(press(&slot).unwrap(), "old");
    }

    #[test]
    fn a_server_turned_off_stops_receiving_audio_even_when_the_new_engine_cant_be_built() {
        let (remote, remote_dropped) = named("server");
        let slot = EngineSlot::new(DictationEngine::built("server", server(1), remote));
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&attempts);
        let failing: BuildEngine = Arc::new(move |_: &SttBackend| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(DictationError::Transcription(
                TranscriptionError::NoNativeStream,
            ))
        });

        settle_now(&slot, local("/missing"), &failing);

        assert!(remote_dropped.load(Ordering::SeqCst));
        assert_eq!(slot.current().backend, local("/missing"));
        assert_eq!(slot.current().model_state(), ModelState::Unbuilt);
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "the pass builds once");
        assert!(matches!(
            press(&slot),
            Err(DictationError::Transcription(_))
        ));
    }

    #[test]
    fn a_server_engine_is_rebuilt_when_its_pairing_moves() {
        let (remote, remote_dropped) = named("old pairing");
        let slot = EngineSlot::new(DictationEngine::built("old pairing", server(1), remote));
        let (build, _) = building("new pairing", Arc::clone(&remote_dropped));

        settle_now(&slot, server(1), &build);
        assert_eq!(press(&slot).unwrap(), "old pairing");

        settle_now(&slot, server(2), &build);

        assert!(remote_dropped.load(Ordering::SeqCst));
        assert_eq!(press(&slot).unwrap(), "new pairing");
    }

    #[test]
    fn a_pass_with_no_new_engine_loads_the_current_model_again() {
        let (executor, _) = named("current");
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let loader = ModelLoader::from_fn(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let slot = EngineSlot::new(
            DictationEngine::built("current", local("/current"), executor).with_loader(loader),
        );
        let (build, _) = building("unused", Arc::new(AtomicBool::new(false)));

        settle_now(&slot, local("/current"), &build);

        assert_eq!(slot.current().model_state(), ModelState::Ready);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_pass_builds_an_engine_that_could_not_be_built() {
        let (build, _) = fails_once(|| Built::of("recovered", named("recovered").0));
        let (old, _) = named("old");
        let slot = EngineSlot::of("old", old);

        settle_now(&slot, local("/new"), &build);
        assert_eq!(slot.current().model_state(), ModelState::Unbuilt);
        settle_now(&slot, local("/new"), &build);

        assert_eq!(slot.current().model_state(), ModelState::Ready);
        assert_eq!(press(&slot).unwrap(), "recovered");
    }

    #[test]
    fn a_pass_loads_the_failed_model_of_an_engine_a_press_built() {
        let failing = Arc::new(AtomicBool::new(true));
        let model = Arc::new(flaky_model(&failing));
        let builds_model = Arc::clone(&model);
        let (build, _) = fails_once(move || {
            Built::of("built", named("built").0).with_loader(builds_model.loader())
        });
        let (old, _) = named("old");
        let slot = EngineSlot::of("old", old);
        settle_now(&slot, local("/new"), &build);
        assert_eq!(press(&slot).unwrap(), "built", "the press builds it");
        assert!(model.loader().load(&CancelToken::never()).is_err());

        assert!(matches!(
            slot.accept_press(),
            Err(DictationError::SpeechModelUnavailable)
        ));
        failing.store(false, Ordering::SeqCst);
        settle_now(&slot, local("/new"), &build);

        assert_eq!(slot.current().model_state(), ModelState::Ready);
        assert!(slot.accept_press().is_ok());
    }

    #[test]
    fn a_settings_change_does_not_stop_a_load() {
        let (executor, _) = named("current");
        let stopped = Arc::new(AtomicBool::new(true));
        let seen = Arc::clone(&stopped);
        let loader = ModelLoader::from_fn(move |cancel| {
            seen.store(cancel.is_cancelled(), Ordering::SeqCst);
            Ok(())
        });
        let slot = EngineSlot::new(
            DictationEngine::built("current", local("/current"), executor).with_loader(loader),
        );
        let (build, _) = building("unused", Arc::new(AtomicBool::new(false)));
        let changed = CancelToken::new();
        changed.cancel();

        settle(
            &slot,
            &Gate::new(),
            local("/current"),
            &build,
            &changed,
            &CancelToken::never(),
        );

        assert!(!stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn a_pass_preloads_the_voice_models_only_while_owner_only_is_on() {
        for (file, expected) in [("", 0), ("[dictation]\nown_voice_only = true\n", 1)] {
            let home = tempfile::tempdir().unwrap();
            let cache = settings_file(home.path(), file);
            let (executor, preloads) = voice_preloads();
            let slot = EngineSlot::new(DictationEngine::built(
                "current",
                target(&cache, home.path()),
                executor,
            ));
            let follower = follower(
                &slot,
                building("unused", Arc::new(AtomicBool::new(false))).0,
                cache,
                home.path(),
                tonic_health::server::health_reporter().0,
            );

            follower.follow(&CancelToken::never(), &CancelToken::never());

            assert_eq!(preloads.load(Ordering::SeqCst), expected, "{file:?}");
        }
    }

    #[tokio::test]
    async fn health_mirrors_where_the_model_stands() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "");
        let failing = Arc::new(AtomicBool::new(true));
        let model = flaky_model(&failing);
        let (executor, _) = named("current");
        let slot = EngineSlot::new(
            DictationEngine::built("current", target(&cache, home.path()), executor)
                .with_loader(model.loader()),
        );
        let (health, service) = health_service();
        let follower = Arc::new(follower(
            &slot,
            building("unused", Arc::new(AtomicBool::new(false))).0,
            cache,
            home.path(),
            health,
        ));
        let pass = |follower: &Arc<EngineFollower>| {
            let following = Arc::clone(follower);
            tokio::task::spawn_blocking(move || {
                following.follow(&CancelToken::never(), &CancelToken::never());
            })
        };
        let mut published = None;

        follower.announce().await;
        assert_eq!(dictation_health(&service).await, Status::Unknown);

        pass(&follower).await.unwrap();
        follower.publish(&mut published).await;
        assert_eq!(dictation_health(&service).await, Status::NotServing);

        failing.store(false, Ordering::SeqCst);
        pass(&follower).await.unwrap();
        follower.publish(&mut published).await;
        assert_eq!(
            dictation_health(&service).await,
            Status::NotServing,
            "a pass, as any settings change runs, leaves a failed model alone"
        );

        assert!(slot.accept_press().is_err());
        pass(&follower).await.unwrap();
        follower.publish(&mut published).await;
        assert_eq!(dictation_health(&service).await, Status::Serving);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_press_loads_the_model_again_without_a_settings_change() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "");
        let failing = Arc::new(AtomicBool::new(true));
        let model = flaky_model(&failing);
        let (executor, _) = named("current");
        let slot = EngineSlot::new(
            DictationEngine::built("current", target(&cache, home.path()), executor)
                .with_loader(model.loader()),
        );
        let (health, service) = health_service();
        let follower = follower(&slot, by_backend(), cache, home.path(), health);
        follower.announce().await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(follower.run(shutdown.clone()));
        until_health(&service, Status::NotServing).await;

        failing.store(false, Ordering::SeqCst);
        tokio::time::sleep(POLL * 2).await;
        assert_eq!(
            slot.current().model_state(),
            ModelState::Failed,
            "nothing loads it again before a press"
        );
        assert!(matches!(
            slot.accept_press(),
            Err(DictationError::SpeechModelUnavailable)
        ));

        until_health(&service, Status::Serving).await;
        assert!(slot.accept_press().is_ok());
        assert!(!slot.current().needs_load(), "no pass is due once it loads");

        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn health_follows_an_engine_a_press_built() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "");
        // The pass's build fails; the press's succeeds.
        let (build, attempts) = fails_once(|| Built::of("built", named("built").0));
        let slot = EngineSlot::new(DictationEngine::unbuilt(
            target(&cache, home.path()),
            Arc::clone(&build),
        ));
        let (health, service) = health_service();
        let follower = follower(&slot, build, cache, home.path(), health);
        follower.announce().await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(follower.run(shutdown.clone()));
        for _ in 0..300 {
            if attempts.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(dictation_health(&service).await, Status::NotServing);

        assert_eq!(press(&slot).unwrap(), "built");

        until_health(&service, Status::Serving).await;

        shutdown.cancel();
        task.await.unwrap();
    }

    #[test]
    fn a_legacy_parakeet_engine_moves_once_the_default_model_lands() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let models = aria_settings::config::models_dir(home.path());
        let legacy = models.join(aria_settings::config::model_folder::PARAKEET_FP32);
        let primary = models.join(aria_settings::config::model_folder::PARAKEET);
        std::fs::create_dir_all(&legacy).unwrap();
        let legacy_vocab = legacy.join("vocab.txt");
        std::fs::write(&legacy_vocab, b"").unwrap();
        std::fs::set_permissions(&legacy_vocab, std::fs::Permissions::from_mode(0o644)).unwrap();

        let cache = settings_file(home.path(), "[stt]\nbackend = \"parakeet\"\n");
        let legacy_backend =
            aria_voice::stt::resolve_backend_fallback(target(&cache, home.path()), home.path());
        assert_eq!(
            legacy_backend,
            SttBackend::Local(SttConfig::Parakeet {
                model_directory: legacy.clone(),
                device: auto_device(DaemonLifetime::Persistent),
            })
        );
        let slot = EngineSlot::new(DictationEngine::built(
            "parakeet",
            legacy_backend.clone(),
            named("parakeet").0,
        ));
        let follower = follower(
            &slot,
            by_backend(),
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );

        assert!(!follower.moved());

        std::fs::create_dir_all(&primary).unwrap();
        std::fs::write(primary.join("vocab.txt"), b"").unwrap();
        assert!(!follower.moved());

        for file in aria_stt::parakeet::MODEL {
            std::fs::write(primary.join(file.file_name), b"").unwrap();
        }
        assert!(follower.moved());
        follower.follow(&CancelToken::never(), &CancelToken::never());
        assert_eq!(
            slot.current().backend,
            SttBackend::Local(SttConfig::Parakeet {
                model_directory: primary,
                device: auto_device(DaemonLifetime::Persistent),
            })
        );
        assert!(!follower.moved());

        let pinned_cache = settings_file(
            home.path(),
            &format!(
                "[stt]\nbackend = \"parakeet\"\nmodel = \"{}\"\n",
                legacy.display()
            ),
        );
        let pinned_slot = EngineSlot::new(DictationEngine::built(
            "parakeet",
            legacy_backend,
            named("parakeet").0,
        ));
        let pinned_follower = super::tests::follower(
            &pinned_slot,
            by_backend(),
            pinned_cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );
        assert!(!pinned_follower.moved());
    }

    struct SilentModel;

    impl Recognizer for SilentModel {
        fn validate_language(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _: &[f32],
            _: &Language,
            _: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            unreachable!("not used")
        }
    }

    fn standby_builder() -> (BuildStandby, Arc<AtomicUsize>) {
        let loads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&loads);
        let build: BuildStandby = Arc::new(move |config: &SttConfig| {
            let loads = Arc::clone(&counted);
            let model = Arc::new(ModelLoad::standby(move |_cancel| {
                loads.fetch_add(1, Ordering::SeqCst);
                Ok(SilentModel)
            }));
            let loader = model.loader();
            let executor = Box::new(WakeOnPress {
                name: config.backend_name(),
                model,
            });
            Ok(Built::of(config.backend_name(), executor).with_loader(loader))
        });
        (build, loads)
    }

    struct WakeOnPress {
        name: &'static str,
        model: Arc<ModelLoad<SilentModel>>,
    }

    impl DictationExecutor for WakeOnPress {
        fn execute(
            &self,
            _: DictationSettings,
            _: PressAudio,
            _: &Arc<ExecutionControl>,
            _: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            self.model
                .validate_language(&Language::Automatic, &CancelToken::never())
                .map_err(DictationError::Transcription)?;
            Ok(Executed {
                result: DictationResult {
                    text: self.name.to_owned(),
                    own_voice: false,
                },
                return_offer: None,
                delivered: None,
            })
        }

        fn transcribe(
            &self,
            _: &mut RecordingReader,
            _: &Language,
            _: bool,
            _: Option<&aria_settings::Directory>,
            _: &Cleanup,
            _: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            panic!("these tests only press");
        }
    }

    struct BlockingPress {
        started: std::sync::mpsc::SyncSender<()>,
        finish: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl DictationExecutor for BlockingPress {
        fn execute(
            &self,
            _: DictationSettings,
            _: PressAudio,
            _: &Arc<ExecutionControl>,
            _: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            self.started.send(()).ok();
            self.finish.lock().unwrap().recv().ok();
            Ok(Executed {
                result: DictationResult {
                    text: "done".to_owned(),
                    own_voice: false,
                },
                return_offer: None,
                delivered: None,
            })
        }

        fn transcribe(
            &self,
            _: &mut RecordingReader,
            _: &Language,
            _: bool,
            _: Option<&aria_settings::Directory>,
            _: &Cleanup,
            _: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            panic!("these tests only press");
        }
    }

    fn loaded_local_slot(
        home: &std::path::Path,
        cache: &SettingsCache,
        executor: super::super::assembly::RuntimeExecutor,
    ) -> EngineSlot {
        let model = ModelLoad::new(|_| Ok(1_u32));
        let slot = EngineSlot::new(
            DictationEngine::built("whisper-candle", target(cache, home), executor)
                .with_loader(model.loader()),
        );
        slot.current().load_model(&CancelToken::never()).unwrap();
        slot
    }

    #[tokio::test]
    async fn an_idle_local_model_unloads_into_standby_while_health_stays_serving() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nbackend = \"whisper-candle\"\n");
        let (old, old_dropped) = named("whisper-candle");
        let slot = loaded_local_slot(home.path(), &cache, old);

        let (build_standby, loads) = standby_builder();
        let (health, service) = health_service();
        let mut follower = follower(&slot, by_backend(), cache, home.path(), health);
        follower.build_standby = build_standby;
        follower.announce().await;
        assert_eq!(dictation_health(&service).await, Status::Serving);

        let now = Instant::now();
        follower.unload_if_idle(now);
        assert!(!old_dropped.load(Ordering::SeqCst), "not idle long enough");

        follower.unload_if_idle(now + IDLE_UNLOAD_AFTER);

        let mut published = Some(ServingStatus::Serving);
        follower.publish(&mut published).await;
        assert!(old_dropped.load(Ordering::SeqCst));
        assert_eq!(slot.current().model_state(), ModelState::Standby);
        assert!(!follower.is_due());
        assert_eq!(dictation_health(&service).await, Status::Serving);
        assert_eq!(loads.load(Ordering::SeqCst), 0);

        assert_eq!(press(&slot).unwrap(), "whisper-candle");
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert_eq!(slot.current().model_state(), ModelState::Ready);
    }

    #[test]
    fn an_active_operation_prevents_idle_unload_and_resets_the_idle_clock() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nbackend = \"whisper-candle\"\n");
        let (started, running) = std::sync::mpsc::sync_channel(1);
        let (finish, finishing) = std::sync::mpsc::sync_channel(1);
        let slot = loaded_local_slot(
            home.path(),
            &cache,
            Box::new(BlockingPress {
                started,
                finish: std::sync::Mutex::new(finishing),
            }),
        );

        let follower = follower(
            &slot,
            by_backend(),
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );

        let past_idle = Instant::now() + IDLE_UNLOAD_AFTER;
        let gate_claim = follower.microphone.admit_enrollment().unwrap();
        follower.unload_if_idle(past_idle);
        assert_eq!(slot.current().model_state(), ModelState::Ready);
        drop(gate_claim);

        thread::scope(|scope| {
            let pressing = scope.spawn(|| press(&slot));
            running.recv().unwrap();
            follower.unload_if_idle(past_idle);
            assert_eq!(slot.current().model_state(), ModelState::Ready);
            thread::sleep(Duration::from_millis(2));
            finish.send(()).unwrap();
            assert_eq!(pressing.join().unwrap().unwrap(), "done");
        });

        follower.unload_if_idle(past_idle);
        assert_eq!(
            slot.current().model_state(),
            ModelState::Ready,
            "completion reset the idle timer"
        );
        follower.unload_if_idle(Instant::now() + IDLE_UNLOAD_AFTER);
        assert_eq!(slot.current().model_state(), ModelState::Standby);
    }

    #[test]
    fn idle_unload_builds_standby_before_claiming_the_microphone() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nbackend = \"whisper-candle\"\n");
        let (old, _) = named("whisper-candle");
        let slot = loaded_local_slot(home.path(), &cache, old);

        let gate_free_during_build = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&gate_free_during_build);
        let mut follower = follower(
            &slot,
            by_backend(),
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );
        let microphone = Arc::clone(&follower.microphone);
        let (inner_standby, _) = standby_builder();
        follower.build_standby = Arc::new(move |config| {
            observed.store(microphone.admit_enrollment().is_some(), Ordering::SeqCst);
            inner_standby(config)
        });

        follower.unload_if_idle(Instant::now() + IDLE_UNLOAD_AFTER);

        assert!(gate_free_during_build.load(Ordering::SeqCst));
        assert_eq!(slot.current().model_state(), ModelState::Standby);
    }

    #[test]
    fn a_failed_standby_build_backs_off_instead_of_retrying_immediately() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nbackend = \"whisper-candle\"\n");
        let (old, _) = named("whisper-candle");
        let slot = loaded_local_slot(home.path(), &cache, old);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&attempts);
        let mut follower = follower(
            &slot,
            by_backend(),
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );
        follower.build_standby = Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(DictationError::Transcription(
                TranscriptionError::NoNativeStream,
            ))
        });

        let past_idle = Instant::now() + IDLE_UNLOAD_AFTER;
        thread::sleep(Duration::from_millis(2));
        follower.unload_if_idle(past_idle);
        follower.unload_if_idle(past_idle);

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(slot.current().model_state(), ModelState::Ready);
    }

    #[test]
    fn unrelated_settings_change_in_standby_does_not_wake_model_or_preload_voices() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(
            home.path(),
            "[stt]\nbackend = \"whisper-candle\"\n[dictation]\nown_voice_only = true\n",
        );
        let loads = Arc::new(AtomicUsize::new(0));
        let load_count = Arc::clone(&loads);
        let model = ModelLoad::standby(move |_| {
            load_count.fetch_add(1, Ordering::SeqCst);
            Ok(1_u32)
        });
        let (executor, preloads) = voice_preloads();
        let slot = EngineSlot::new(
            DictationEngine::built("whisper-candle", target(&cache, home.path()), executor)
                .with_loader(model.loader()),
        );
        let follower = follower(
            &slot,
            by_backend(),
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );

        follower.follow(&CancelToken::never(), &CancelToken::never());

        assert_eq!(slot.current().model_state(), ModelState::Standby);
        assert_eq!(loads.load(Ordering::SeqCst), 0);
        assert_eq!(preloads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn switching_engines_in_standby_loads_the_new_engine_eagerly() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nbackend = \"parakeet\"\n");
        let (old, old_dropped) = named("whisper-candle");
        let old_model = ModelLoad::standby(|_| Ok(1_u32));
        let slot = EngineSlot::new(
            DictationEngine::built("whisper-candle", local("/whisper"), old)
                .with_loader(old_model.loader()),
        );
        let (build, loaded_after_drop) = building("parakeet", Arc::clone(&old_dropped));
        let follower = follower(
            &slot,
            build,
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );

        follower.follow(&CancelToken::never(), &CancelToken::never());

        assert!(old_dropped.load(Ordering::SeqCst));
        assert!(loaded_after_drop.load(Ordering::SeqCst));
        assert_eq!(slot.current().model_state(), ModelState::Ready);
        assert_eq!(press(&slot).unwrap(), "parakeet");
    }

    #[test]
    fn a_server_engine_never_unloads_into_standby() {
        let home = tempfile::tempdir().unwrap();
        let cache = settings_file(home.path(), "[stt]\nruns_on = \"server\"\n");
        let (remote, remote_dropped) = named("server");
        let slot = EngineSlot::new(DictationEngine::built("server", server(1), remote));
        let follower = follower(
            &slot,
            by_backend(),
            cache,
            home.path(),
            tonic_health::server::health_reporter().0,
        );

        follower.unload_if_idle(Instant::now() + IDLE_UNLOAD_AFTER);

        assert!(!remote_dropped.load(Ordering::SeqCst));
        assert_eq!(slot.current().model_state(), ModelState::Ready);
    }
}
