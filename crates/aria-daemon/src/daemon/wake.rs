//! Wake-word detection in the daemon: the detector the settings select,
//! how it rides the microphone, and the trigger that turns a detection into a
//! dictation.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use aria_wake::livekit::{Config as LiveKitConfig, LiveKitWakeWord};
use aria_wake::openwakeword::{Config as OpenWakeWordConfig, OpenWakeWord};

use tokio_util::sync::CancellationToken;
use tonic_health::ServingStatus;
use tonic_health::server::HealthReporter;

use crate::ipc::WAKE_WORD_HEALTH_SERVICE;
use aria_kit::audio::{
    CaptureError, Inputs, Microphone, PreparedMicrophone, WakeWordEvent, WakeWordMonitor,
};
use aria_primitives::error_chain;
use aria_settings::WakeEngine;
use aria_settings::{DeliveryMode, DictationOverrides};
use aria_voice::dictation::{
    DictationError, DictationOutcome, DictationRequest, EscapeRule, StopMode,
};

use super::DictationInitializationError;
use super::dictation::DictationRuntimeError;
use super::dictation::{DictationCallError, DictationHandle};
use super::operation::join_failure;
use super::tasks::Supervised;

const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(in crate::daemon) enum WakeDetector {
    OpenWakeWord(Box<OpenWakeWord>),
    LiveKit(Box<LiveKitWakeWord>),
}

impl WakeDetector {
    pub(super) fn load(
        backend: WakeEngine,
        classifier: PathBuf,
        threshold: f32,
    ) -> Result<Self, DictationInitializationError> {
        let started = Instant::now();
        let detector = match backend {
            WakeEngine::OpenWakeWord => {
                let config = OpenWakeWordConfig::new(classifier, threshold)
                    .map_err(DictationInitializationError::WakeConfiguration)?;
                OpenWakeWord::load_from(&config)
                    .map(|detector| Self::OpenWakeWord(Box::new(detector)))
                    .map_err(DictationInitializationError::WakeModel)?
            }
            WakeEngine::LiveKit => {
                let config = LiveKitConfig::new(classifier, threshold)
                    .map_err(DictationInitializationError::WakeConfiguration)?;
                LiveKitWakeWord::load_from(&config)
                    .map(|detector| Self::LiveKit(Box::new(detector)))
                    .map_err(DictationInitializationError::WakeModel)?
            }
        };
        tracing::info!(
            engine = backend.name(),
            load_ms = started.elapsed().as_millis(),
            "wake-word model loaded"
        );
        Ok(detector)
    }

    pub(super) fn open_microphone(
        self,
        microphone: PreparedMicrophone,
    ) -> Result<(Microphone, WakeWordMonitor), CaptureError> {
        match self {
            Self::OpenWakeWord(detector) => microphone.open_with_wake_word(*detector),
            Self::LiveKit(detector) => microphone.open_with_wake_word(*detector),
        }
    }
}

pub(super) struct WakeTrigger {
    monitor: WakeWordMonitor,
    dictation: DictationHandle,
    health: HealthReporter,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WakeExit {
    Shutdown,
    Failed,
}

impl Supervised for WakeTrigger {
    async fn run(self, shutdown: CancellationToken) {
        let health = self.health.clone();
        let listener_shutdown = shutdown.clone();
        let mut listener = tokio::task::spawn_blocking(move || self.listen(listener_shutdown));

        let exit = tokio::select! {
            result = &mut listener => listener_exit(result),
            () = shutdown.cancelled() => listener_exit(listener.await),
        };
        report_exit(exit, &health).await;
    }
}

impl WakeTrigger {
    pub(super) fn new(
        monitor: WakeWordMonitor,
        dictation: DictationHandle,
        health: HealthReporter,
    ) -> Self {
        Self {
            monitor,
            dictation,
            health,
        }
    }

    /// Registers the initial status. Awaited before the daemon serves, so a
    /// health check can never find the wake service unregistered.
    pub(super) async fn announce(&self) {
        self.health
            .set_service_status(WAKE_WORD_HEALTH_SERVICE, ServingStatus::Serving)
            .await;
    }

    fn listen(self, shutdown: CancellationToken) -> WakeExit {
        while !shutdown.is_cancelled() {
            match self.monitor.wait_timeout(MONITOR_POLL_INTERVAL) {
                Ok(Some(WakeWordEvent::Detected)) => self.activate(),
                Ok(Some(WakeWordEvent::Failed(failure))) => {
                    tracing::error!(
                        trigger = "wake_word",
                        error = %error_chain(&failure),
                        "wake-word monitoring stopped"
                    );
                    return WakeExit::Failed;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::error!(
                        trigger = "wake_word",
                        %error,
                        "wake-word monitoring stopped"
                    );
                    return WakeExit::Failed;
                }
            }
        }
        WakeExit::Shutdown
    }

    fn activate(&self) {
        tracing::info!(trigger = "wake_word", "wake word detected");
        let request = DictationRequest {
            stop_mode: StopMode::OnSilence,
            route: aria_voice::dictation::DictationRoute::Deliver(DictationOverrides {
                output_mode: None,
                // Hands-free: one insert once recording stops, never live keystrokes.
                delivery_mode: Some(DeliveryMode::Complete),
            }),
            project: aria_voice::dictation::ProjectChoice::Default,
            // The Mac heard the wake word, and its held stream has the words after it.
            inputs: Inputs::Local,
        };
        // Daemon shutdown reaches the operation through the actor, which also
        // releases this blocking wait by answering it.
        // Hands-free, so no client can cancel it: Escape does.
        let result = self.dictation.start_blocking(request, EscapeRule::Cancels);
        match result {
            Ok(DictationOutcome::Completed(_)) => tracing::info!(
                trigger = "wake_word",
                status = "completed",
                "wake-word dictation finished"
            ),
            Ok(DictationOutcome::StopAccepted) => tracing::warn!(
                trigger = "wake_word",
                status = "stop_accepted",
                "wake-word dictation finished without starting a recording"
            ),
            Err(DictationCallError::Runtime(DictationRuntimeError::Execution(
                DictationError::Cancelled,
            ))) => tracing::info!(
                trigger = "wake_word",
                status = "cancelled",
                "wake-word dictation finished"
            ),
            Err(DictationCallError::Unavailable) => tracing::info!(
                trigger = "wake_word",
                status = "unavailable",
                "wake-word dictation did not run; the daemon is stopping"
            ),
            Err(error @ (DictationCallError::Runtime(_) | DictationCallError::JobFailed)) => {
                tracing::warn!(
                    trigger = "wake_word",
                    status = "failed",
                    %error,
                    "wake-word dictation finished"
                );
                // A failure before the pipeline's suspension guard existed —
                // a settings read, a coordinator build, a panic in that
                // window — leaves the monitor triggered and deaf. Resuming an
                // armed monitor is harmless, so every failure re-arms.
                self.resume_monitor();
            }
        }
    }

    fn resume_monitor(&self) {
        if let Err(error) = self.monitor.resume() {
            tracing::error!(
                trigger = "wake_word",
                %error,
                "wake-word monitoring could not resume"
            );
        }
    }
}

fn listener_exit(result: Result<WakeExit, tokio::task::JoinError>) -> WakeExit {
    match result {
        Ok(exit) => exit,
        Err(error) => {
            tracing::error!(
                reason = join_failure(&error),
                "wake-word listener ended unexpectedly"
            );
            WakeExit::Failed
        }
    }
}

async fn report_exit(exit: WakeExit, health: &HealthReporter) {
    if exit == WakeExit::Failed {
        health
            .set_service_status(WAKE_WORD_HEALTH_SERVICE, ServingStatus::NotServing)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use tonic_health::pb::HealthCheckRequest;
    use tonic_health::pb::health_check_response::ServingStatus;
    use tonic_health::pb::health_server::Health;
    use tonic_health::server::HealthService;

    use super::*;

    #[tokio::test]
    async fn a_failed_exit_degrades_only_wake_health() {
        let (reporter, _server) = tonic_health::server::health_reporter();
        reporter
            .set_service_status(
                WAKE_WORD_HEALTH_SERVICE,
                tonic_health::ServingStatus::Serving,
            )
            .await;
        let service = HealthService::from_health_reporter(reporter.clone());

        report_exit(WakeExit::Failed, &reporter).await;

        for (name, expected) in [
            (WAKE_WORD_HEALTH_SERVICE, ServingStatus::NotServing),
            ("", ServingStatus::Serving),
        ] {
            let response = service
                .check(tonic::Request::new(HealthCheckRequest {
                    service: name.to_owned(),
                }))
                .await
                .expect("the health check should answer");
            assert_eq!(response.into_inner().status(), expected, "{name:?}");
        }
    }
}
