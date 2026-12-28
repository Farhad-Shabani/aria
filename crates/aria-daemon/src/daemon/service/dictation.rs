//! The dictation service: one utterance recorded, transcribed, delivered.

use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_stream::{Stream, StreamExt, wrappers::ReceiverStream};
use tonic::{Request, Response, Status};

use crate::ipc::wire;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_voice::dictation::{DictationRequest, EscapeRule, RecordingId};

use super::super::dictation::{AutoStopRule, DictationHandle, DictationRuntime};
use super::super::server::ActivityGuard;
use super::invalid_request;

/// Buffers progress without blocking the daemon. Full queues drop stages;
/// clients use `Recording` to enable stop and `Transcribing` to release input.
const STAGE_CAPACITY: usize = 16;

type StartStream = Pin<Box<dyn Stream<Item = Result<wire::StartDictationResponse, Status>> + Send>>;

pub(in crate::daemon) struct DictationRpc {
    dictation: DictationHandle,
    /// Stops named recordings directly, including silence-triggered ones.
    runtime: Arc<DictationRuntime>,
}

impl DictationRpc {
    pub(in crate::daemon) fn new(
        dictation: DictationHandle,
        runtime: Arc<DictationRuntime>,
    ) -> Self {
        Self { dictation, runtime }
    }
}

#[tonic::async_trait]
impl wire::dictation_service_server::DictationService for DictationRpc {
    type StartStream = StartStream;

    async fn start(
        &self,
        mut request: Request<wire::StartDictationRequest>,
    ) -> Result<Response<Self::StartStream>, Status> {
        const METHOD: &str = "DictationService/Start";
        // Kept by the worker: an on-demand daemon otherwise sees the
        // handler return and shuts down mid-press.
        let activity = ActivityGuard::take(&mut request);
        if activity.is_none() {
            tracing::warn!(
                method = METHOD,
                "no activity guard; an on-demand daemon may idle out"
            );
        }
        let request = request.into_inner();
        let escape = EscapeRule::from(&request);
        let request =
            DictationRequest::try_from(request).map_err(|error| invalid_request(METHOD, &error))?;
        #[cfg(feature = "latency-bench")]
        aria_kit::marks::requested();

        let (stages, progress) = mpsc::channel(STAGE_CAPACITY);
        let events = self.runtime.emitter_for_call(move |stage| {
            let _ = stages.try_send(Ok(stage.into()));
        });
        let pending = self
            .dictation
            .submit(request, AutoStopRule::Setting, escape, Some(events))
            .await
            .map_err(|error| super::failed(METHOD, &error))?;

        // The worker owns `pending`: dropping it cancels the press, which is
        // what a client hanging up should do.
        let (answer, answered) = mpsc::channel(1);
        tokio::spawn(async move {
            let _activity = activity;
            tokio::select! {
                outcome = pending.wait() => {
                    let message = match outcome {
                        Ok(outcome) => {
                            super::served(METHOD);
                            Ok(outcome.into())
                        }
                        Err(error) => Err(super::failed(METHOD, &error)),
                    };
                    let _ = answer.send(message).await;
                }
                () = answer.closed() => {}
            }
        });
        // Stages cross their own thread, and an error ends the stream, so the
        // outcome waits until that thread is done. It ends with the press.
        let messages = ReceiverStream::new(progress).chain(ReceiverStream::new(answered));
        Ok(Response::new(Box::pin(messages)))
    }

    async fn stop(
        &self,
        request: Request<wire::StopDictationRequest>,
    ) -> Result<Response<wire::StopDictationResponse>, Status> {
        const METHOD: &str = "DictationService/Stop";
        let recording = match request.into_inner().recording_id {
            0 => {
                return Err(super::failed(
                    METHOD,
                    RpcFailure::new(RpcErrorCode::InvalidRequest, "a stop names a recording"),
                ));
            }
            id => RecordingId(id),
        };
        let was_recording = self.runtime.stop_recording(recording);
        tracing::info!(
            method = METHOD,
            status = "ok",
            %recording,
            was_recording,
            "request served"
        );
        Ok(Response::new(wire::StopDictationResponse { was_recording }))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::thread;

    use crate::daemon::testing::{HostedDaemon, client_runtime};
    use crate::daemon::{
        ClientError, DaemonEvent, DictationOutcome, DictationRequest, DictationResult,
        DictationStage, StopMode,
    };
    use crate::ipc::wire;
    use aria_kit::audio::canonical_fixture;
    use aria_settings::rpc::RpcErrorCode;
    use aria_voice::dictation::EscapeRule;
    use aria_voice::dictation::testing::{
        CrashesAfterRecording, EDGE_WAIT, Edge, HEARD, PressSpy, RecordsUntilStopped,
        recording_started,
    };

    fn transcript_only(stop_mode: StopMode) -> DictationRequest {
        DictationRequest {
            route: aria_voice::dictation::DictationRoute::TranscriptOnly,
            ..DictationRequest::new(stop_mode)
        }
    }

    fn rpc_code(error: &ClientError) -> RpcErrorCode {
        match error {
            ClientError::Rpc(failure) => failure.code,
            other => panic!("expected a typed daemon failure, got {other}"),
        }
    }

    fn missing_model(home: &Path, capture: &Path) -> String {
        format!(
            "[stt]\nbackend = \"whisper\"\nmodel = \"{}\"\n[capture]\nbackend = \"wav_file\"\npath = \"{}\"\n",
            home.join("missing-model.bin").display(),
            capture.display(),
        )
    }

    #[test]
    fn a_press_without_a_model_fails_typed_and_the_daemon_keeps_serving() {
        let daemon = HostedDaemon::configured(|home| missing_model(home, &canonical_fixture(home)));
        let session = daemon.session();
        let watcher = daemon.session().events().expect("a watcher subscribes");
        let mut stages = Vec::new();

        let error = session
            .request_dictation(transcript_only(StopMode::OnSilence), |stage| {
                stages.push(stage.clone());
            })
            .expect_err("a missing model must fail the press");

        assert_eq!(rpc_code(&error), RpcErrorCode::TranscriptionFailed);
        assert!(
            matches!(stages.first(), Some(DictationStage::Recording { .. })),
            "{stages:?}"
        );
        let broadcast = watcher
            .map(|event| event.expect("the watcher's stream stays readable"))
            .find(|event| matches!(event, DaemonEvent::Dictation(DictationStage::Failed(_))));
        assert!(broadcast.is_some(), "other sessions hear the failure");
        session
            .get_settings()
            .expect("a failed press leaves the daemon usable");
        drop(session);
        daemon.stop();
    }

    #[test]
    fn every_client_hears_a_crashed_press_end_and_the_next_one_runs() {
        let daemon = HostedDaemon::scripted(CrashesAfterRecording);
        let session = daemon.session();
        let watcher = daemon.session().events().expect("a watcher subscribes");

        for _press in 0..2 {
            let error = session
                .request_dictation(transcript_only(StopMode::Manual), |_| {})
                .expect_err("the press crashed");
            assert_eq!(rpc_code(&error), RpcErrorCode::Internal);
        }
        drop(session);
        daemon.stop();

        let stages: Vec<_> = watcher
            .map_while(Result::ok)
            .filter_map(|event| match event {
                DaemonEvent::Dictation(stage) => Some(stage.label()),
                _ => None,
            })
            .collect();
        let press = ["recording", "transcribing", "failed"];
        assert_eq!(stages, [press, press].concat());
    }

    #[test]
    fn an_unreadable_capture_fails_as_a_capture_failure() {
        let daemon = HostedDaemon::configured(|home| missing_model(home, &home.join("absent.wav")));

        let error = daemon
            .session()
            .request_dictation(transcript_only(StopMode::OnSilence), |_| {})
            .expect_err("a capture that cannot open must fail the press");

        assert_eq!(rpc_code(&error), RpcErrorCode::CaptureFailed);
        daemon.stop();
    }

    #[test]
    fn a_second_press_is_busy_unless_it_toggles_the_first_off() {
        let (executor, edges) = RecordsUntilStopped::new();
        let daemon = HostedDaemon::scripted(executor);

        let (first, busy, toggle, late_stop) = thread::scope(|scope| {
            let first = scope.spawn(|| {
                daemon
                    .session()
                    .request_dictation(transcript_only(StopMode::Manual), |_| {})
            });
            let recording = recording_started(&edges);
            let session = daemon.session();
            let busy = session.request_dictation(transcript_only(StopMode::OnSilence), |_| {});
            let toggle = session.request_dictation(transcript_only(StopMode::Manual), |_| {});
            let first = first.join().expect("the first press does not panic");
            let late_stop = session
                .stop_dictation(recording)
                .expect("a late stop is answered");
            (first, busy, toggle, late_stop)
        });

        assert_eq!(
            rpc_code(&busy.expect_err("an on-silence press is busy")),
            RpcErrorCode::Busy
        );
        assert!(matches!(toggle, Ok(DictationOutcome::StopAccepted)));
        assert!(matches!(
            first,
            Ok(DictationOutcome::Completed(DictationResult { text, .. })) if text == HEARD
        ));
        assert!(!late_stop, "a finished recording takes no stop");
        assert_eq!(edges.try_recv(), Ok(Edge::Stopped));
        daemon.stop();
    }

    #[test]
    fn a_caller_that_disconnects_mid_press_cancels_it_and_frees_the_microphone() {
        let (executor, edges) = RecordsUntilStopped::new();
        let daemon = HostedDaemon::scripted(executor);
        let client = client_runtime();

        // A raw gRPC call, because a `DaemonSession` can't be dropped mid-press.
        client.block_on(async {
            let mut dictation =
                wire::dictation_service_client::DictationServiceClient::new(daemon.channel().await);
            let request = wire::StartDictationRequest::from(transcript_only(StopMode::Manual));
            let _abandoned = dictation.start(request).await.expect("the press starts");
            recording_started(&edges);
        });
        drop(client);

        assert_eq!(edges.recv_timeout(EDGE_WAIT), Ok(Edge::Cancelled));
        let session = daemon.session();
        thread::scope(|scope| {
            let next = scope
                .spawn(|| session.request_dictation(transcript_only(StopMode::Manual), |_| {}));
            let recording = recording_started(&edges);
            assert!(
                session
                    .stop_dictation(recording)
                    .expect("the stop is answered")
            );
            assert!(
                next.join().expect("the next press does not panic").is_ok(),
                "the next press is admitted"
            );
        });
        drop(session);
        daemon.stop();
    }

    #[test]
    fn the_escape_flag_reaches_the_press_as_its_rule() {
        let spy = PressSpy::default();
        let daemon = HostedDaemon::scripted(spy.clone());
        let client = client_runtime();

        // A raw gRPC call, because a `DaemonSession` never asks for Escape.
        client.block_on(async {
            let mut dictation =
                wire::dictation_service_client::DictationServiceClient::new(daemon.channel().await);
            for escape_cancels in [true, false] {
                let request = wire::StartDictationRequest {
                    escape_cancels,
                    ..wire::StartDictationRequest::from(transcript_only(StopMode::Manual))
                };
                let mut stages = dictation
                    .start(request)
                    .await
                    .expect("the press starts")
                    .into_inner();
                while let Ok(Some(_)) = stages.message().await {}
            }
        });

        let escapes: Vec<_> = spy.runs().iter().map(|(_, escape)| *escape).collect();
        assert_eq!(escapes, [EscapeRule::Cancels, EscapeRule::Passes]);
        daemon.stop();
    }

    #[cfg(feature = "latency-bench")]
    mod hosted {
        use std::sync::Arc;
        use std::time::Duration;

        use aria_kit::audio::{PushedFeed, RecordingReader, pcm16_from_f32};
        use aria_platform::delivery::{DeliveryError, OutputMode};
        use aria_settings::{DeliveryMode, DictationOverrides};
        use aria_voice::dictation::testing::WatchLog;
        use aria_voice::dictation::{DictationRoute, ProjectChoice};

        use super::*;
        use crate::daemon::hosted::Hosting;
        use crate::daemon::inference::host::tests::Fixture;
        use crate::daemon::{HostedCapture, HostedPress};

        fn copied(stop_mode: StopMode) -> DictationRequest {
            DictationRequest {
                route: DictationRoute::Deliver(DictationOverrides {
                    output_mode: Some(OutputMode::Copy),
                    delivery_mode: Some(DeliveryMode::Complete),
                }),
                project: ProjectChoice::Off,
                ..DictationRequest::new(stop_mode)
            }
        }

        fn hosted_press(ready: impl FnOnce() + Send + 'static) -> HostedPress {
            let audio = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../aria-wake/tests/fixtures/negative.wav");
            let mut speech =
                RecordingReader::from_wav_file(audio).expect("the speech fixture reads");
            speech.fill().expect("the speech fixture fills");
            let samples: Vec<i16> = speech
                .samples()
                .iter()
                .copied()
                .map(pcm16_from_f32)
                .collect();
            let mut chunks = samples.chunks(1_600).map(<[i16]>::to_vec);
            let first = chunks.next().expect("the speech fixture holds audio");
            let (feed, rest) = std::sync::mpsc::channel();
            for chunk in chunks {
                feed.send(chunk).expect("the feed is open");
            }
            HostedPress::new(
                PushedFeed::new(first, rest, Duration::from_secs(5), |_end| {}),
                ready,
            )
        }

        #[tokio::test]
        async fn a_hosted_press_records_its_audio_and_delivers_through_the_watch() {
            let server = Fixture::start().await;
            let capture = HostedCapture::new();
            let watch = Arc::new(WatchLog::default());
            // Allowing delivery would overwrite the system clipboard.
            watch
                .refusing
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let hosting = Hosting::default()
                .capturing(capture.clone())
                .watching(watch.clone());
            let daemon = tokio::task::spawn_blocking(|| {
                HostedDaemon::configured_with(hosting, |_| {
                    "[stt]\nruns_on = \"server\"\n".to_owned()
                })
            })
            .await
            .unwrap();
            server.pair_home(daemon.home().to_owned()).await;
            let (ready, readied) = std::sync::mpsc::channel();
            assert!(
                capture
                    .push(hosted_press(move || ready.send(()).unwrap()))
                    .is_ok()
            );

            let outcome = tokio::task::spawn_blocking(move || {
                let outcome = daemon
                    .session()
                    .request_dictation(copied(StopMode::Manual), |_| {});
                daemon.stop();
                outcome
            })
            .await
            .unwrap();

            let error = outcome.expect_err("the watch refused the copy");
            assert_eq!(rpc_code(&error), RpcErrorCode::DeliveryTargetChanged);
            assert!(readied.try_recv().is_ok(), "capture said it was ready");
            server.stop().await;
            assert_eq!(watch.admitted(), [None]);
            let seen = watch.seen();
            assert!(
                matches!(
                    seen.as_slice(),
                    [seen] if seen.text.contains("native words")
                        && seen.outcome == Err(DeliveryError::TargetChanged.to_string())
                ),
                "{seen:?}"
            );
        }

        #[test]
        fn a_start_with_no_hosted_press_fails_whatever_capture_the_settings_choose() {
            let daemon = HostedDaemon::configured_with(
                Hosting::default().capturing(HostedCapture::new()),
                |home| missing_model(home, &canonical_fixture(home)),
            );

            let error = daemon
                .session()
                .request_dictation(transcript_only(StopMode::Manual), |_| {})
                .expect_err("a Start with no hosted press records nothing");

            assert_eq!(rpc_code(&error), RpcErrorCode::CaptureFailed);
            daemon.stop();
        }
    }
}
