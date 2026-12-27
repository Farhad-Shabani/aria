use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aria_stt::EngineConfig;
use futures_util::Stream;
use tokio::net::{TcpListener, UnixListener};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tonic::service::interceptor::InterceptedService;

use super::pairing_id;
use crate::daemon::DaemonLifetime;
use crate::daemon::config::auto_device;
use crate::daemon::server::lan::connections::{self, Admitted};
use crate::daemon::server::lan::tls::{Lease, Leased, secured};
use crate::daemon::server::lan::{
    LAN_KEEPALIVE_INTERVAL, LAN_KEEPALIVE_TIMEOUT, MAX_LAN_CONNECTIONS, MAX_LAN_STREAMS,
    PAIRING_LEASE, TLS_HANDSHAKE_TIMEOUT,
};
use crate::daemon::server::local::same_user;
use crate::daemon::service::{
    InferenceAdminRpc, InferencePairingRpc, InferenceRpc, authenticate_inference as authenticate,
};
use crate::daemon::shutdown::{ShutdownError, ShutdownSignal};
use crate::ipc::wire;
use aria_platform::runtime::{PreparedRuntimePaths, RuntimeError};
use aria_primitives::cancel::CancelToken;
use aria_primitives::local_socket::{ExclusiveListener, LocalSocketError};
use aria_settings::config::ConfigError;
use aria_settings::{SettingsCache, SettingsPoll};
use aria_voice::config::SttBackend;
use aria_voice::stt::TranscriptionError;

use super::engine::Engine;
use super::identity::{self, ServerAccess};
use super::{Paths, tls};
use crate::inference::{MAX_AUDIO_MESSAGE_BYTES, MAX_RESPONSE_BYTES};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const CONNECTION_DRAIN: Duration = Duration::from_secs(4);
const MAX_WIRE_MESSAGE: usize = MAX_AUDIO_MESSAGE_BYTES + 1024;

pub fn serve_inference(bind: SocketAddr) -> Result<(), InferenceHostError> {
    run(bind).map_err(InferenceHostError)
}

fn run(address: SocketAddr) -> Result<(), HostFailure> {
    let shutdown = ShutdownSignal::install()?;
    let home = aria_settings::config::home_directory()?;
    // A headless server reads engine keys and never writes.
    let cache = Arc::new(
        SettingsCache::open(aria_settings::default_path(&home), home.clone())
            .map_err(ConfigError::from)?,
    );
    // The host keeps its model loaded, as a persistent daemon does.
    let configured = SttBackend::load(
        &cache.effective(),
        &home,
        pairing_id(&home),
        auto_device(DaemonLifetime::Persistent),
    );
    let config = match configured.clone() {
        SttBackend::Local(engine) => {
            EngineConfig::try_from(aria_voice::stt::resolve_parakeet_fallback(engine, &home))?
        }
        SttBackend::Server(_) => {
            return Err(HostFailure::Model(TranscriptionError::UnsupportedBackend {
                backend: aria_settings::config::backend::SERVER,
            }));
        }
    };
    let state = Paths::in_home(&home);
    let runtime_paths = state.runtime().prepare()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("aria-inference")
        .build()
        .map_err(HostFailure::Io)?;
    let _poll = SettingsPoll::spawn(Arc::clone(&cache)).map_err(ConfigError::from)?;
    let result = runtime.block_on(async {
        tokio::spawn(warn_on_drift(cache, configured, home));
        Host::bind(address, &state, &runtime_paths)?
            .serve(config, shutdown)
            .await
    });
    runtime.shutdown_timeout(Duration::ZERO);
    result
}

/// The host loads its engine once, so an engine change in the settings file
/// waits for a restart. It warns once each time the file starts to differ.
async fn warn_on_drift(cache: Arc<SettingsCache>, serving: SttBackend, home: PathBuf) {
    let mut status = cache.status();
    let mut drifted = false;
    while status.changed().await.is_ok() {
        let named = SttBackend::load(
            &cache.effective(),
            &home,
            pairing_id(&home),
            auto_device(DaemonLifetime::Persistent),
        );
        let now = named != serving;
        if now && !drifted {
            tracing::warn!(
                serving = serving.backend_name(),
                named = named.backend_name(),
                "the engine settings changed; restart `aria serve` to apply them"
            );
        }
        drifted = now;
    }
}

/// The LAN and same-user listeners and the pairing state, ready to load the model.
struct Host {
    // Held for the host's life, so no second host binds its socket.
    _ownership: ExclusiveListener,
    access: Arc<ServerAccess>,
    acceptor: TlsAcceptor,
    public: TcpListener,
    private: UnixListener,
    jobs: TaskTracker,
}

impl Host {
    /// Must run inside a tokio runtime: the listeners register with its reactor.
    fn bind(
        address: SocketAddr,
        state: &Paths,
        runtime: &PreparedRuntimePaths,
    ) -> Result<Self, HostFailure> {
        let ownership = ExclusiveListener::bind(runtime.socket_path(), runtime.lock_path())?;
        let access = ServerAccess::load_or_create(&state.server_identity())?;
        let acceptor = tls::server(&access)?;
        let public = std::net::TcpListener::bind(address).map_err(HostFailure::Io)?;
        public.set_nonblocking(true).map_err(HostFailure::Io)?;
        let public = TcpListener::from_std(public).map_err(HostFailure::Io)?;
        let private =
            UnixListener::from_std(ownership.listener().try_clone().map_err(HostFailure::Io)?)
                .map_err(HostFailure::Io)?;
        Ok(Self {
            _ownership: ownership,
            access,
            acceptor,
            public,
            private,
            jobs: TaskTracker::new(),
        })
    }

    async fn serve(
        self,
        config: EngineConfig,
        mut shutdown: ShutdownSignal,
    ) -> Result<(), HostFailure> {
        let Some(engine) = self.load_engine(config, &mut shutdown).await? else {
            return Ok(());
        };
        let Self {
            access,
            acceptor,
            public,
            private,
            jobs,
            ..
        } = self;
        let engine = Arc::new(engine);
        let router = public_router(Arc::clone(&engine), Arc::clone(&access), jobs.clone()).await;
        let admin = admin_router(Arc::clone(&access), jobs.clone());
        let address = public.local_addr().map_err(HostFailure::Io)?;
        let stop = CancellationToken::new();
        let public_serving = router.serve_with_incoming_shutdown(
            incoming(public, acceptor, Arc::clone(&access)),
            stop.clone().cancelled_owned(),
        );
        let private_serving =
            admin.serve_with_incoming_shutdown(same_user(private), stop.clone().cancelled_owned());
        tokio::pin!(public_serving, private_serving);
        tracing::info!(engine = engine.name(), %address, "inference server ready");
        let (result, ended) = tokio::select! {
            result = &mut public_serving => (result.map_err(HostFailure::Transport), Ended::Public),
            result = &mut private_serving => (result.map_err(HostFailure::Transport), Ended::Private),
            result = shutdown.triggered() => (result.map_err(HostFailure::Shutdown), Ended::Signal),
        };
        let drain_deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        access.stop();
        stop.cancel();
        jobs.close();
        let drained = tokio::time::timeout(CONNECTION_DRAIN, async {
            if ended != Ended::Public {
                (&mut public_serving)
                    .await
                    .map_err(HostFailure::Transport)?;
            }
            if ended != Ended::Private {
                (&mut private_serving)
                    .await
                    .map_err(HostFailure::Transport)?;
            }
            Ok::<_, HostFailure>(())
        })
        .await;
        if let Ok(Err(error)) = drained {
            return Err(error);
        }
        if tokio::time::timeout_at(drain_deadline, jobs.wait())
            .await
            .is_err()
        {
            return Err(HostFailure::Drain);
        }
        result
    }

    /// Loads the model, or stops cleanly when shutdown arrives first.
    async fn load_engine(
        &self,
        config: EngineConfig,
        shutdown: &mut ShutdownSignal,
    ) -> Result<Option<Engine>, HostFailure> {
        let cancel = CancelToken::new();
        let loading_cancel = cancel.clone();
        let mut loading = self
            .jobs
            .spawn_blocking(move || Engine::load(config, &loading_cancel));
        tokio::select! {
            result = &mut loading => {
                let engine = result.map_err(|_| HostFailure::Worker)?;
                engine.map(Some).map_err(HostFailure::Model)
            }
            signal = shutdown.triggered() => {
                cancel.cancel();
                self.access.stop();
                self.jobs.close();
                if tokio::time::timeout(SHUTDOWN_GRACE, self.jobs.wait()).await.is_err() {
                    return Err(HostFailure::Drain);
                }
                signal.map_err(HostFailure::Shutdown).map(|()| None)
            }
        }
    }
}

/// A server that stopped on its own needs no drain.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ended {
    Public,
    Private,
    Signal,
}

async fn public_router(
    engine: Arc<Engine>,
    access: Arc<ServerAccess>,
    jobs: TaskTracker,
) -> tonic::transport::server::Router {
    let (health, service) = tonic_health::server::health_reporter();
    health
        .set_serving::<wire::inference_service_server::InferenceServiceServer<InferenceRpc>>()
        .await;
    let authentication = Arc::clone(&access);
    let paired = move |request: tonic::Request<()>| {
        authenticate("InferenceService/Recognize", &authentication, &request)?;
        Ok(request)
    };
    tonic::transport::Server::builder()
        .concurrency_limit_per_connection(MAX_LAN_STREAMS)
        .max_concurrent_streams(Some(MAX_LAN_STREAMS as u32))
        .http2_keepalive_interval(Some(LAN_KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(LAN_KEEPALIVE_TIMEOUT))
        .add_service(
            wire::inference_service_server::InferenceServiceServer::new(InferenceRpc::new(
                Arc::clone(&engine),
                Arc::clone(&access),
                jobs.clone(),
            ))
            .max_decoding_message_size(MAX_WIRE_MESSAGE)
            .max_encoding_message_size(MAX_RESPONSE_BYTES),
        )
        .add_service(
            wire::inference_pairing_service_server::InferencePairingServiceServer::new(
                InferencePairingRpc::new(Arc::clone(&access), jobs.clone()),
            )
            .max_decoding_message_size(1024),
        )
        .add_service(InterceptedService::new(service, paired))
}

fn admin_router(access: Arc<ServerAccess>, jobs: TaskTracker) -> tonic::transport::server::Router {
    tonic::transport::Server::builder()
        .concurrency_limit_per_connection(MAX_LAN_STREAMS)
        .max_concurrent_streams(Some(MAX_LAN_STREAMS as u32))
        .add_service(
            wire::inference_admin_service_server::InferenceAdminServiceServer::new(
                InferenceAdminRpc::new(Arc::clone(&access), jobs),
            )
            .max_decoding_message_size(4096),
        )
}

fn incoming(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    access: Arc<ServerAccess>,
) -> impl Stream<Item = io::Result<Leased<TlsStream<Admitted>>>> {
    let admitted = connections::admitted(listener, MAX_LAN_CONNECTIONS);
    secured(
        acceptor,
        admitted,
        TLS_HANDSHAKE_TIMEOUT,
        MAX_LAN_CONNECTIONS,
        move |pin| match pin.and_then(|pin| access.connection(pin)) {
            Some(cancel) => Lease::UntilCancelled(cancel),
            None => Lease::For(PAIRING_LEASE),
        },
    )
}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct InferenceHostError(HostFailure);

#[derive(Debug, thiserror::Error)]
enum HostFailure {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Paths(#[from] RuntimeError),
    #[error(transparent)]
    Socket(#[from] LocalSocketError),
    #[error(transparent)]
    Identity(#[from] identity::Error),
    #[error(transparent)]
    Tls(#[from] tls::Error),
    #[error(transparent)]
    Shutdown(#[from] ShutdownError),
    #[error("loading the inference engine failed")]
    Model(#[from] TranscriptionError),
    #[error("opening the inference listener or runtime failed")]
    Io(#[source] io::Error),
    #[error("the inference transport failed")]
    Transport(#[source] tonic::transport::Error),
    #[error("the inference worker stopped unexpectedly")]
    Worker,
    #[error("inference did not stop within its shutdown grace")]
    Drain,
}

#[cfg(test)]
pub(in crate::daemon) mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use rustls_pki_types::CertificateDer;
    use rustls_pki_types::pem::PemObject;
    use tokio::sync::Notify;
    use tonic::transport::Channel;

    use super::super::identity::{ClientIdentity, Invitation};
    use super::*;
    use crate::daemon::relay::fingerprint;
    use crate::inference::Event;
    use aria_kit::audio::{Recording, RecordingReader};
    use aria_kit::transcription::{Cadence, TimedWord, TranscriptUpdate};
    use aria_settings::config::ServerEndpoint;
    use aria_voice::stt::{
        ChunkStream, Emitted, Hypothesis, Language, Recognizer, Stream as RecognitionStream,
        Streaming, Transcription, Whole, WindowOpening,
    };

    #[derive(Default)]
    pub(in crate::daemon) struct Observed {
        pub(in crate::daemon) calls: AtomicUsize,
        pub(in crate::daemon) native: AtomicUsize,
        pub(in crate::daemon) samples: std::sync::Mutex<Vec<Vec<f32>>>,
        pub(in crate::daemon) languages: std::sync::Mutex<Vec<String>>,
        entered: Notify,
        cancelled: Notify,
        hold: AtomicBool,
    }

    struct ReleaseOnDrop(Arc<Observed>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.hold.store(false, Ordering::SeqCst);
        }
    }

    struct Fake(Arc<Observed>);

    impl Recognizer for Fake {
        fn validate_language(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }
        fn recognize_with(
            &self,
            samples: &[f32],
            language: &Language,
            cancel: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            assert!(!samples.is_empty());
            self.0.samples.lock().unwrap().push(samples.to_vec());
            self.0
                .languages
                .lock()
                .unwrap()
                .push(language.as_str().to_owned());
            self.0.calls.fetch_add(1, Ordering::SeqCst);
            self.0.entered.notify_one();
            while self.0.hold.load(Ordering::SeqCst) {
                if cancel.is_cancelled() {
                    self.0.cancelled.notify_one();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if cancel.is_cancelled() {
                return Err(TranscriptionError::Cancelled);
            }
            Ok(Hypothesis::new("raw model words"))
        }
        fn open_stream(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
            self.0.native.fetch_add(1, Ordering::SeqCst);
            Ok(Some(Box::new(Native)))
        }
    }

    struct Native;
    impl ChunkStream for Native {
        fn chunk_samples(&self) -> usize {
            160
        }
        fn feed(&mut self, _: &[f32]) -> Result<Emitted, TranscriptionError> {
            Ok(Emitted {
                words: Hypothesis::new("native words"),
                joins_previous: false,
            })
        }
    }

    pub(in crate::daemon) struct Fixture {
        access: Arc<ServerAccess>,
        client: ClientIdentity,
        invite: Invitation,
        channel: Channel,
        pub(in crate::daemon) observed: Arc<Observed>,
        stop: CancellationToken,
        serving: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
        jobs: TaskTracker,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        pub(in crate::daemon) async fn start() -> Self {
            let observed = Arc::new(Observed::default());
            Self::with_model(
                "whisper",
                Some(RecognitionStream::Native),
                Box::new(Fake(Arc::clone(&observed))),
                observed,
            )
            .await
        }

        pub(in crate::daemon) async fn with_model(
            name: &'static str,
            stream: Option<RecognitionStream>,
            recognizer: Box<dyn Recognizer>,
            observed: Arc<Observed>,
        ) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let access =
                ServerAccess::load_or_create(&directory.path().join("server.json")).unwrap();
            let client =
                ClientIdentity::load_or_create(&directory.path().join("client.json")).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let invite = access
                .issue(
                    &ServerEndpoint::parse(&format!("https://{}", listener.local_addr().unwrap()))
                        .unwrap(),
                )
                .unwrap();
            let engine = Arc::new(Engine::new(name, stream, recognizer));
            let jobs = TaskTracker::new();
            let router = public_router(engine, Arc::clone(&access), jobs.clone()).await;
            let stop = CancellationToken::new();
            let serving = tokio::spawn(router.serve_with_incoming_shutdown(
                incoming(listener, tls::server(&access).unwrap(), Arc::clone(&access)),
                stop.clone().cancelled_owned(),
            ));
            let channel = tls::invited_endpoint(&client.credentials().unwrap(), &invite)
                .unwrap()
                .connect()
                .await
                .unwrap();
            Self {
                access,
                client,
                invite,
                channel,
                observed,
                stop,
                serving,
                jobs,
                _directory: directory,
            }
        }

        async fn pair(&mut self) {
            wire::inference_pairing_service_client::InferencePairingServiceClient::new(
                self.channel.clone(),
            )
            .pair(wire::InferencePairRequest {
                code: self.invite.code.clone(),
            })
            .await
            .unwrap();
            self.client.remember(&self.invite).unwrap();
            self.channel = tls::endpoint(
                &self.client.credentials().unwrap(),
                self.client.pinned_server().unwrap(),
            )
            .unwrap()
            .connect()
            .await
            .unwrap();
        }

        fn pin(&self) -> [u8; 32] {
            fingerprint(
                &CertificateDer::from_pem_slice(
                    self.client
                        .credentials()
                        .unwrap()
                        .certificate_pem
                        .as_bytes(),
                )
                .unwrap(),
            )
        }

        pub(in crate::daemon) fn endpoint(&self) -> &ServerEndpoint {
            &self.invite.endpoint
        }

        /// A fresh home paired with this server.
        pub(in crate::daemon) async fn paired_client(&self) -> PairedClient {
            let home = tempfile::tempdir().unwrap();
            self.pair_home(home.path().to_owned()).await;
            PairedClient { home }
        }

        /// Blocks the fake model until the guard drops.
        fn hold_model(&self) -> ReleaseOnDrop {
            self.observed.hold.store(true, Ordering::SeqCst);
            ReleaseOnDrop(Arc::clone(&self.observed))
        }

        async fn model_cancelled(&self) {
            tokio::time::timeout(Duration::from_secs(2), self.observed.cancelled.notified())
                .await
                .unwrap();
        }

        pub(in crate::daemon) async fn pair_home(&self, home: PathBuf) {
            let invitation = serde_json::to_string(&self.invite).unwrap();
            tokio::task::spawn_blocking(move || {
                super::super::pairing::pair_server(&home, &invitation).unwrap()
            })
            .await
            .unwrap();
        }

        pub(in crate::daemon) async fn pair_via(&self, home: PathBuf, endpoint: ServerEndpoint) {
            let invite = super::super::identity::Invitation {
                endpoint,
                certificate_pem: self.invite.certificate_pem.clone(),
                fingerprint: self.invite.fingerprint,
                code: self.invite.code.clone(),
            };
            let invitation = serde_json::to_string(&invite).unwrap();
            tokio::task::spawn_blocking(move || {
                super::super::pairing::pair_server(&home, &invitation).unwrap()
            })
            .await
            .unwrap();
        }

        async fn idle(&self) {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match self.access.admit(self.pin()) {
                        Ok(admission) => {
                            drop(admission);
                            return;
                        }
                        Err(super::super::identity::Error::Busy) => tokio::task::yield_now().await,
                        Err(error) => panic!("unexpected admission failure: {error}"),
                    }
                }
            })
            .await
            .unwrap();
        }

        pub(in crate::daemon) async fn stop(self) {
            self.access.stop();
            self.stop.cancel();
            self.jobs.close();
            tokio::time::timeout(Duration::from_secs(2), self.jobs.wait())
                .await
                .unwrap();
            self.serving.await.unwrap().unwrap();
        }
    }

    pub(in crate::daemon) struct PairedClient {
        pub(in crate::daemon) home: tempfile::TempDir,
    }

    impl PairedClient {
        pub(in crate::daemon) fn recognizer(&self) -> super::super::client::RemoteRecognizer {
            super::super::client::RemoteRecognizer::open(self.home.path()).unwrap()
        }
    }

    fn start(strategy: wire::RecognitionStrategy) -> wire::InferenceRequest {
        wire::InferenceRequest {
            body: Some(wire::inference_request::Body::Start(wire::InferenceStart {
                engine_id: "whisper".into(),
                language: "auto".into(),
                strategy: strategy as i32,
                ..Default::default()
            })),
        }
    }
    fn audio(bytes: Vec<u8>) -> wire::InferenceRequest {
        wire::InferenceRequest {
            body: Some(wire::inference_request::Body::Audio(bytes)),
        }
    }
    fn stop() -> wire::InferenceRequest {
        wire::InferenceRequest {
            body: Some(wire::inference_request::Body::Stop(wire::InferenceStop {})),
        }
    }
    fn recording() -> Vec<wire::InferenceRequest> {
        vec![
            start(wire::RecognitionStrategy::Whole),
            audio([0x00, 0x10].repeat(160)),
            stop(),
        ]
    }
    async fn recognize(
        channel: Channel,
        messages: Vec<wire::InferenceRequest>,
    ) -> Result<wire::InferenceComplete, tonic::Status> {
        let response = wire::inference_service_client::InferenceServiceClient::new(channel)
            .recognize(tokio_stream::iter(messages))
            .await?;
        completed(response.into_inner()).await
    }

    async fn completed(
        mut stream: tonic::Streaming<wire::InferenceResponse>,
    ) -> Result<wire::InferenceComplete, tonic::Status> {
        let mut complete = None;
        while let Some(event) = stream.message().await? {
            assert!(complete.is_none(), "no response follows Complete");
            if let Some(wire::inference_response::Body::Complete(transcript)) = event.body {
                complete = Some(transcript);
            }
        }
        complete.ok_or_else(|| tonic::Status::internal("missing completion"))
    }
    async fn info(channel: Channel) -> Result<wire::InferenceInfoResponse, tonic::Status> {
        wire::inference_service_client::InferenceServiceClient::new(channel)
            .get_info(wire::InferenceInfoRequest {})
            .await
            .map(tonic::Response::into_inner)
    }

    #[tokio::test]
    async fn revocation_releases_idle_connection_slots() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;
        let mut legitimate =
            ClientIdentity::load_or_create(&fixture._directory.path().join("legitimate.json"))
                .unwrap();
        let invitation = fixture.access.issue(fixture.endpoint()).unwrap();
        let certificate = CertificateDer::from_pem_slice(
            legitimate.credentials().unwrap().certificate_pem.as_bytes(),
        )
        .unwrap();
        fixture
            .access
            .pair(fingerprint(&certificate), &invitation.code)
            .unwrap();
        legitimate.remember(&invitation).unwrap();

        let endpoint = tls::endpoint(
            &fixture.client.credentials().unwrap(),
            fixture.client.pinned_server().unwrap(),
        )
        .unwrap();
        let mut held = vec![fixture.channel.clone()];
        for _ in 1..connections::MAX_CONNECTIONS_PER_PEER {
            let channel = endpoint.connect().await.unwrap();
            info(channel.clone()).await.unwrap();
            held.push(channel);
        }
        fixture.access.revoke(fixture.pin()).unwrap();

        let endpoint = tls::endpoint(
            &legitimate.credentials().unwrap(),
            legitimate.pinned_server().unwrap(),
        )
        .unwrap();
        let admitted = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(channel) = endpoint.connect().await
                    && info(channel).await.is_ok()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        drop(held);
        fixture.stop().await;
        assert!(admitted.is_ok(), "revoked connections retained every slot");
    }

    #[tokio::test]
    async fn an_unpaired_client_is_refused_and_a_code_pairs_once() {
        let mut fixture = Fixture::start().await;
        assert_eq!(
            info(fixture.channel.clone()).await.unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
        fixture.pair().await;
        let replay = wire::inference_pairing_service_client::InferencePairingServiceClient::new(
            fixture.channel.clone(),
        )
        .pair(wire::InferencePairRequest {
            code: fixture.invite.code.clone(),
        })
        .await
        .unwrap_err();
        assert_eq!(replay.code(), tonic::Code::Unauthenticated);
        assert_eq!(
            info(fixture.channel.clone()).await.unwrap().engine_id,
            "whisper"
        );
        fixture.stop().await;
    }

    #[tokio::test]
    async fn a_paired_client_recognizes_whole_and_streaming() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;
        for _ in 0..2 {
            let response = recognize(fixture.channel.clone(), recording())
                .await
                .unwrap();
            assert_eq!(response.text, "raw model words");
            assert_eq!(response.engine_id, "whisper");
        }
        let response = recognize(
            fixture.channel.clone(),
            vec![
                start(wire::RecognitionStrategy::Streaming),
                audio([0x00, 0x10].repeat(160)),
                stop(),
            ],
        )
        .await
        .unwrap();
        assert!(response.text.contains("native words"));
        assert_eq!(fixture.observed.calls.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.observed.native.load(Ordering::SeqCst), 1);
        fixture.stop().await;
    }

    async fn spelling_server() -> Fixture {
        struct Spelling;

        impl Recognizer for Spelling {
            fn validate_language(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                samples: &[f32],
                _: &Language,
                _: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                let word = |start, end| TimedWord { start, end };
                Ok(match samples.len() {
                    16_000 => Hypothesis::with_words(
                        "P Q R",
                        vec![word(0.0, 0.25), word(0.25, 0.5), word(0.5, 1.0)],
                    ),
                    20_000 => Hypothesis::with_words(
                        "P-R-S now",
                        vec![word(0.0, 1.125), word(1.125, 1.25)],
                    ),
                    _ => panic!("unexpected decode window"),
                })
            }
        }

        Fixture::with_model(
            "whisper",
            Some(RecognitionStream::Agreement {
                cadence: Cadence::from_millis(1000, 3000),
                opening: WindowOpening::Anywhere,
                decodes_any_length: true,
            }),
            Box::new(Spelling),
            Arc::new(Observed::default()),
        )
        .await
    }

    #[tokio::test]
    async fn an_older_client_gets_measured_words_and_grouped_spans_for_inferred_words() {
        let mut fixture = spelling_server().await;
        fixture.pair().await;
        let mut client =
            wire::inference_service_client::InferenceServiceClient::new(fixture.channel.clone());
        for revise in [false, true] {
            let (send, receive) = tokio::sync::mpsc::channel(2);
            send.send(start(wire::RecognitionStrategy::Streaming))
                .await
                .unwrap();
            send.send(audio([0, 32].repeat(16_000))).await.unwrap();
            let mut responses = client
                .recognize(tokio_stream::wrappers::ReceiverStream::new(receive))
                .await
                .unwrap()
                .into_inner();
            let preview = responses.message().await.unwrap().unwrap();
            assert!(matches!(
                Event::try_from(preview).unwrap(),
                Event::Update {
                    update: TranscriptUpdate::Provisional { text, .. },
                    ..
                } if text == "P Q R"
            ));
            if revise {
                send.send(audio([0, 32].repeat(4000))).await.unwrap();
            }
            send.send(stop()).await.unwrap();
            drop(send);
            let finalized =
                |message: wire::InferenceResponse| match Event::try_from(message).unwrap() {
                    Event::Update {
                        update: TranscriptUpdate::Finalized(segment),
                        ..
                    } => segment,
                    _ => panic!("expected a finalized segment"),
                };
            if revise {
                let first = finalized(responses.message().await.unwrap().unwrap());
                assert_eq!(first.as_str(), "P");
                assert_eq!(first.word_spans(), Some(std::slice::from_ref(&(0..4000))));
                let rest = finalized(responses.message().await.unwrap().unwrap());
                assert_eq!(rest.as_str(), "R S now");
                assert_eq!(rest.span(), Some(0..20_000));
                assert!(rest.word_sources().is_none());
                assert!(rest.inferred_sources().next().is_none());
                assert_eq!(completed(responses).await.unwrap().text, "P R S now");
            } else {
                let segment = finalized(responses.message().await.unwrap().unwrap());
                assert_eq!(
                    segment.word_spans().unwrap(),
                    &[0..4000, 4000..8000, 8000..16_000]
                );
                assert_eq!(completed(responses).await.unwrap().text, "P Q R");
            }
        }
        fixture.stop().await;
    }

    #[tokio::test]
    async fn remote_words_keep_their_sources_and_settle_only_after_the_tail() {
        let fixture = spelling_server().await;
        let client = fixture.paired_client().await;
        tokio::task::spawn_blocking(move || {
            let transcription = Transcription::<_, Streaming>::delegated(client.recognizer());
            let mut operation = transcription.start(&Language::Automatic).unwrap();
            let (mut recording, mut writer) = Recording::open();
            writer.push(&[0.25; 16_000]);
            assert!(matches!(
                operation.next_update(&mut recording).unwrap(),
                Some(TranscriptUpdate::Provisional { text, .. }) if text == "P Q R"
            ));
            writer.push(&[0.25; 4000]);
            writer.finish();
            let first = operation.next_finalized(&mut recording).unwrap().unwrap();
            assert_eq!(first.as_str(), "P");
            assert_eq!(first.word_spans(), Some(std::slice::from_ref(&(0..4000))));
            assert!(!operation.words_settled());
            let rest = operation.next_finalized(&mut recording).unwrap().unwrap();
            assert_eq!(rest.as_str(), "R S now");
            assert_eq!(rest.span(), Some(0..20_000));
            assert!(
                rest.word_sources()
                    .unwrap()
                    .eq(&[0..18_000, 0..18_000, 18_000..20_000])
            );
            assert_eq!(rest.word_spans(), None);
            assert!(
                rest.inferred_sources()
                    .eq([(0, &(0..18_000)), (1, &(0..18_000))])
            );
            assert!(operation.words_settled());
            assert_eq!(
                operation.finish(&mut recording).unwrap().as_str(),
                "P R S now"
            );
        })
        .await
        .unwrap();
        fixture.stop().await;
    }

    #[tokio::test]
    async fn the_public_port_does_not_serve_admin() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;

        let admin = wire::inference_admin_service_client::InferenceAdminServiceClient::new(
            fixture.channel.clone(),
        )
        .invite(wire::InferenceInviteRequest {
            endpoint: fixture.invite.endpoint.to_string(),
        })
        .await
        .unwrap_err();

        assert_eq!(admin.code(), tonic::Code::Unimplemented);
        fixture.stop().await;
    }

    #[tokio::test]
    async fn whole_only_engines_do_not_advertise_or_accept_streaming() {
        let observed = Arc::new(Observed::default());
        let mut fixture = Fixture::with_model(
            "whisper",
            None,
            Box::new(Fake(Arc::clone(&observed))),
            observed,
        )
        .await;
        fixture.pair().await;
        assert_eq!(
            info(fixture.channel.clone()).await.unwrap().strategies,
            vec![wire::RecognitionStrategy::Whole as i32]
        );
        let error = recognize(
            fixture.channel.clone(),
            vec![
                start(wire::RecognitionStrategy::Streaming),
                audio(vec![0, 1]),
                stop(),
            ],
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unimplemented);
        assert_eq!(fixture.observed.native.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.observed.calls.load(Ordering::SeqCst), 0);
        fixture.stop().await;
    }

    #[tokio::test]
    async fn disconnect_while_waiting_for_audio_releases_the_worker() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;
        let (send, receive) = tokio::sync::mpsc::channel(1);
        send.send(start(wire::RecognitionStrategy::Streaming))
            .await
            .unwrap();
        let response =
            wire::inference_service_client::InferenceServiceClient::new(fixture.channel.clone())
                .recognize(tokio_stream::wrappers::ReceiverStream::new(receive))
                .await
                .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while fixture.observed.native.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(response);
        drop(send);
        fixture.idle().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn malformed_uploads_never_reach_the_model() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;
        let cases = vec![
            vec![audio(vec![1, 2]), stop()],
            vec![start(wire::RecognitionStrategy::Whole), audio(vec![1, 2])],
            vec![
                start(wire::RecognitionStrategy::Whole),
                audio(vec![1]),
                stop(),
            ],
            vec![start(wire::RecognitionStrategy::Whole), stop()],
            vec![
                start(wire::RecognitionStrategy::Whole),
                start(wire::RecognitionStrategy::Whole),
            ],
            vec![
                start(wire::RecognitionStrategy::Whole),
                audio(vec![1, 2]),
                stop(),
                stop(),
            ],
        ];
        for messages in cases {
            assert_eq!(
                recognize(fixture.channel.clone(), messages)
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::InvalidArgument
            );
            fixture.idle().await;
        }
        let too_large = vec![
            start(wire::RecognitionStrategy::Whole),
            audio(vec![1; MAX_AUDIO_MESSAGE_BYTES + 2]),
            stop(),
        ];
        assert_eq!(
            recognize(fixture.channel.clone(), too_large)
                .await
                .unwrap_err()
                .code(),
            tonic::Code::ResourceExhausted
        );
        fixture.idle().await;
        let mut too_long = vec![start(wire::RecognitionStrategy::Whole)];
        let chunks_past_ten_minutes =
            crate::inference::MAX_AUDIO_BYTES / MAX_AUDIO_MESSAGE_BYTES + 1;
        too_long
            .extend((0..chunks_past_ten_minutes).map(|_| audio(vec![0; MAX_AUDIO_MESSAGE_BYTES])));
        too_long.push(stop());
        assert_eq!(
            recognize(fixture.channel.clone(), too_long)
                .await
                .unwrap_err()
                .code(),
            tonic::Code::ResourceExhausted,
        );
        fixture.idle().await;
        assert_eq!(fixture.observed.calls.load(Ordering::SeqCst), 0);
        assert!(
            recognize(fixture.channel.clone(), recording())
                .await
                .is_ok()
        );
        fixture.stop().await;
    }

    #[tokio::test]
    async fn cancellation_keeps_admission_until_native_work_exits() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;
        let _release = fixture.hold_model();
        let work = tokio::spawn(recognize(fixture.channel.clone(), recording()));
        tokio::time::timeout(Duration::from_secs(2), fixture.observed.entered.notified())
            .await
            .unwrap();
        work.abort();
        let _ = work.await;
        fixture.model_cancelled().await;
        assert_eq!(
            recognize(fixture.channel.clone(), recording())
                .await
                .unwrap_err()
                .code(),
            tonic::Code::ResourceExhausted
        );
        fixture.observed.hold.store(false, Ordering::SeqCst);
        fixture.jobs.close();
        tokio::time::timeout(Duration::from_secs(2), fixture.jobs.wait())
            .await
            .unwrap();
        // The tracker lets go before the worker's returned admission drops.
        fixture.idle().await;
        assert!(
            recognize(fixture.channel.clone(), recording())
                .await
                .is_ok()
        );
        fixture.stop().await;
    }

    #[tokio::test]
    async fn revocation_cancels_active_work_and_denies_existing_channels() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;
        let _release = fixture.hold_model();
        let work = tokio::spawn(recognize(fixture.channel.clone(), recording()));
        tokio::time::timeout(Duration::from_secs(2), fixture.observed.entered.notified())
            .await
            .unwrap();
        fixture.access.revoke(fixture.pin()).unwrap();
        assert!(work.await.unwrap().is_err());
        assert!(info(fixture.channel.clone()).await.is_err());
        fixture.model_cancelled().await;
        fixture.observed.hold.store(false, Ordering::SeqCst);
        fixture.stop().await;
    }

    #[tokio::test]
    async fn caller_deadline_cancels_the_blocking_model() {
        let mut fixture = Fixture::start().await;
        fixture.pair().await;
        let _release = fixture.hold_model();
        let mut request = tonic::Request::new(tokio_stream::iter(recording()));
        request.set_timeout(Duration::from_millis(200));
        let result =
            wire::inference_service_client::InferenceServiceClient::new(fixture.channel.clone())
                .recognize(request)
                .await;
        let result = match result {
            Ok(response) => completed(response.into_inner()).await,
            Err(error) => Err(error),
        };
        assert!(result.is_err());
        fixture.model_cancelled().await;
        fixture.observed.hold.store(false, Ordering::SeqCst);
        fixture.stop().await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires ARIA_TEST_WHISPER_MODEL and real native inference"]
    async fn whisper_headless_loopback_reuses_a_warm_model() {
        use super::super::client::RemoteRecognizer;
        use std::time::Instant;

        aria_stt::whisper::install_logging_hooks();
        let model_path = std::env::var_os("ARIA_TEST_WHISPER_MODEL")
            .expect("set ARIA_TEST_WHISPER_MODEL to the test model");
        let config = EngineConfig::Whisper(aria_stt::whisper::WhisperConfig::new(model_path));
        let name = config.name();
        let stream = config.stream();
        let (model, load_time) = tokio::task::spawn_blocking(move || {
            let began = Instant::now();
            let model = config
                .load(&CancelToken::never())
                .expect("the real model loads without device setup");
            (Arc::new(model), began.elapsed())
        })
        .await
        .unwrap();
        let fixture = Fixture::with_model(
            name,
            stream,
            Box::new(Arc::clone(&model)),
            Arc::new(Observed::default()),
        )
        .await;
        let home = fixture._directory.path().to_owned();
        fixture.pair_home(home.clone()).await;
        tokio::task::spawn_blocking(move || {
            let fixture_audio = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../aria-wake/tests/fixtures/negative.wav");
            let mut recording = RecordingReader::from_wav_file(fixture_audio).unwrap();
            recording.fill().unwrap();
            let samples = recording.samples().to_vec();
            let began = Instant::now();
            let expected = Transcription::complete(model)
                .transcribe_with(&mut recording, &Language::Automatic, &CancelToken::never())
                .unwrap();
            let local_time = began.elapsed();
            let client = RemoteRecognizer::open(&home)
                .unwrap()
                .require_engine(name)
                .unwrap();
            let remote = Transcription::<_, Whole>::delegated(client);
            let mut times = Vec::new();
            for _ in 0..2 {
                let began = Instant::now();
                let actual = remote
                    .transcribe(
                        &mut RecordingReader::from_samples(&samples),
                        &Language::Automatic,
                    )
                    .unwrap();
                times.push(began.elapsed());
                assert_eq!(actual.as_str(), expected.as_str());
                assert!(!actual.as_str().is_empty());
            }
            eprintln!(
                "headless whisper: load={load_time:?}, direct={local_time:?}, loopback={times:?}"
            );
        })
        .await
        .unwrap();
        fixture.stop().await;
    }
}
