pub(in crate::daemon) mod connections;
mod scope;
pub(in crate::daemon) mod tls;

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio_rustls::server::TlsStream;
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;
use tonic_health::pb::health_server::HealthServer;
use tonic_health::server::{HealthReporter, HealthService};
use tonic_web::GrpcWebLayer;
use tower::Layer;

use crate::daemon::relay::{Advert, LanSettings, Pairing, Phones};
use crate::daemon::service::{
    PairingAdminRpc, PairingRpc, PhoneMicrophoneRpc, RelayRpc, SettingsRpc, WatchPairingRpc,
};
use crate::ipc::wire;
use aria_primitives::error_chain;
use connections::Admitted;

use super::{CONNECTION_DRAIN_GRACE, until_grace_after};

/// LAN connections open at once: a few devices, plus dead ones the keepalive
/// has not reaped yet.
pub(in crate::daemon) const MAX_LAN_CONNECTIONS: usize = 16;
/// How many streams may run on one LAN connection. One call at a time holds
/// the recorder or the model. The rest is slack for a settings, info or
/// health call, or a retry.
pub(in crate::daemon) const MAX_LAN_STREAMS: usize = 4;

/// The largest `RelayRequest` the relay will decode. The phone ships 256 KiB
/// chunks; this is generous for one of those and nowhere near a session.
const MAX_RELAY_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// A settings patch is a few hundred bytes; this leaves room for a long
/// vocabulary path and nothing else.
const MAX_SETTINGS_MESSAGE_BYTES: usize = 64 * 1024;
/// A pairing request carries one 32-character code, and any phone on the
/// LAN can send one while a code is live. A Watch pairing carries one
/// fingerprint.
const MAX_PAIR_MESSAGE_BYTES: usize = 1024;
/// One audio chunk and its framing. The handler checks the chunk itself.
const MAX_PHONE_MICROPHONE_MESSAGE_BYTES: usize = crate::ipc::protocol::MAX_PHONE_CHUNK_BYTES + 64;

/// A phone on the LAN finishes its handshake in well under a second. A
/// connection that has not finished by then holds a socket for nothing.
pub(in crate::daemon) const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a connection admitted on a pairing code stays open. Pair is one
/// short call, and the phone opens a fresh connection for everything after.
pub(in crate::daemon) const PAIRING_LEASE: Duration = Duration::from_secs(15);
pub(in crate::daemon) const LAN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
pub(in crate::daemon) const LAN_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// The relay and the port it answers on, together because "served" and
/// "where" are the same decision: carried apart, a mismatch binds a port
/// nobody was told about.
pub(in crate::daemon) struct Relay {
    pub(in crate::daemon) rpc: RelayRpc,
    pub(in crate::daemon) port: u16,
    pub(in crate::daemon) settings: SettingsRpc,
    pub(in crate::daemon) microphone: PhoneMicrophoneRpc,
    pub(in crate::daemon) pairing: Pairing,
    pub(in crate::daemon) instance: String,
}

pub(super) struct Bound {
    router: RelayRouter,
    handshake: tls::Handshake,
    listener: TcpListener,
}

type RelayRouter = tonic::transport::server::Router<
    tower::layer::util::Stack<scope::Scope, tower::layer::util::Identity>,
>;

/// What opening the LAN produced. Any part may be missing; the unix socket
/// serves regardless.
#[derive(Default)]
pub(super) struct Opened {
    pub(super) bound: Option<Bound>,
    pub(super) advert: Option<Advert>,
    /// Present exactly when `bound` is: a code is worth showing only while a
    /// phone can redeem it. Unix socket only.
    pub(super) admin: Option<PairingAdminRpc>,
}

pub(super) async fn open(relay: Relay, health: &HealthReporter) -> Opened {
    let Relay {
        rpc,
        port,
        settings,
        microphone,
        pairing,
        instance,
    } = relay;
    // Its own reporter, not the daemon's. Sharing one would answer a LAN
    // client's health query for every service it cannot reach, which is a
    // free inventory of what this Mac runs. The daemon's reporter learns of
    // the relay too, so a local client can ask whether it opened.
    let (relay_health, _service) = tonic_health::server::health_reporter();
    relay_health
        .set_serving::<wire::relay_service_server::RelayServiceServer<RelayRpc>>()
        .await;
    let handshake = match tls::Handshake::new(&pairing) {
        Ok(handshake) => handshake,
        Err(error) => {
            tracing::error!(
                error = %error_chain(&error),
                "the pairing certificate is unusable; the relay is off"
            );
            return Opened::default();
        }
    };
    let router = router(
        rpc,
        LanSettings::new(settings),
        microphone,
        relay_health,
        Arc::clone(&pairing.phones),
    );
    let admin = PairingAdminRpc::new(
        Arc::clone(&pairing.phones),
        instance,
        pairing.certificate_fingerprint,
    );
    bind(
        router,
        handshake,
        port,
        admin,
        &pairing.certificate_fingerprint,
        health,
    )
    .await
}

/// The relay also answers gRPC-Web for a Watch with only an HTTPS stack.
/// Generic services let tests build the router without a model.
fn router<R, P>(
    relay: R,
    settings: P,
    microphone: PhoneMicrophoneRpc,
    health: HealthReporter,
    phones: Arc<Phones>,
) -> RelayRouter
where
    R: wire::relay_service_server::RelayService,
    P: wire::settings_service_server::SettingsService,
{
    let pair = PairingRpc::new(Arc::clone(&phones));
    let pair_watch = WatchPairingRpc::new(Arc::clone(&phones));
    tonic::transport::Server::builder()
        // Even a paired client gets no more streams than a phone needs.
        .concurrency_limit_per_connection(MAX_LAN_STREAMS)
        .max_concurrent_streams(Some(MAX_LAN_STREAMS as u32))
        // A phone that walks out of range sends no FIN. Without keepalive the
        // connection sits open until something else times it out.
        .http2_keepalive_interval(Some(LAN_KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(LAN_KEEPALIVE_TIMEOUT))
        .layer(scope::Scope::new(phones))
        .add_service(GrpcWebLayer::new().layer(
            wire::relay_service_server::RelayServiceServer::new(relay)
                // Bound each message before the handler sees it. The upload
                // collector separately caps the total session payload.
                .max_decoding_message_size(MAX_RELAY_MESSAGE_BYTES),
        ))
        .add_service(
            wire::settings_service_server::SettingsServiceServer::new(settings)
                .max_decoding_message_size(MAX_SETTINGS_MESSAGE_BYTES),
        )
        .add_service(
            wire::phone_microphone_service_server::PhoneMicrophoneServiceServer::new(microphone)
                .max_decoding_message_size(MAX_PHONE_MICROPHONE_MESSAGE_BYTES),
        )
        .add_service(
            wire::pairing_service_server::PairingServiceServer::new(pair)
                .max_decoding_message_size(MAX_PAIR_MESSAGE_BYTES),
        )
        .add_service(
            wire::watch_pairing_service_server::WatchPairingServiceServer::new(pair_watch)
                .max_decoding_message_size(MAX_PAIR_MESSAGE_BYTES),
        )
        // The phone checks the Mac is up before it records, and this is the
        // check every gRPC client already has.
        .add_service(HealthServer::new(HealthService::from_health_reporter(
            health,
        )))
}

/// Binds the port and, only then, lets the unix socket issue codes.
async fn bind(
    router: RelayRouter,
    handshake: tls::Handshake,
    port: u16,
    admin: PairingAdminRpc,
    fingerprint: &[u8; 32],
    health: &HealthReporter,
) -> Opened {
    let listener = match TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await {
        Ok(listener) => listener,
        Err(error) => {
            // Not fatal by design: the daemon still serves every local client
            // over its socket. Only the phone loses its way in.
            tracing::error!(%error, port, "failed to bind the relay port; serving locally only");
            return Opened::default();
        }
    };
    health
        .set_serving::<wire::relay_service_server::RelayServiceServer<RelayRpc>>()
        .await;

    // What the OS actually gave us. A configured port of 0 means an ephemeral
    // one, and advertising the request rather than the result would send
    // every phone to the wrong place.
    let port = match listener.local_addr() {
        Ok(address) => address.port(),
        Err(error) => {
            tracing::error!(%error, "the relay port is unreadable; not advertising");
            return Opened {
                bound: Some(Bound {
                    router,
                    handshake,
                    listener,
                }),
                advert: None,
                admin: Some(admin),
            };
        }
    };
    let advert = Advert::register(port, *fingerprint)
        .await
        .inspect_err(|error| {
            tracing::error!(error = %error_chain(error), "the relay is not discoverable");
        })
        .ok();
    tracing::info!(port, "relay listening on the LAN");
    Opened {
        bound: Some(Bound {
            router,
            handshake,
            listener,
        }),
        advert,
        admin: Some(admin),
    }
}

/// Ends at most `CONNECTION_DRAIN_GRACE` after `stop`.
pub(super) async fn serve(bound: Option<Bound>, stop: CancellationToken) {
    let Some(Bound {
        router,
        handshake,
        listener,
    }) = bound
    else {
        return;
    };
    let serving = router.serve_with_incoming_shutdown(
        incoming(listener, handshake),
        stop.clone().cancelled_owned(),
    );
    match until_grace_after(serving, stop.cancelled_owned(), CONNECTION_DRAIN_GRACE).await {
        Some(Ok(())) => {}
        Some(Err(error)) => {
            tracing::error!(error = %error_chain(&error), "the relay listener failed");
        }
        None => tracing::warn!("LAN connections outlived the drain; they close with the daemon"),
    }
}

fn incoming(
    listener: TcpListener,
    handshake: tls::Handshake,
) -> impl Stream<Item = io::Result<tls::Leased<TlsStream<Admitted>>>> {
    handshake.secured(
        connections::admitted(listener, MAX_LAN_CONNECTIONS),
        TLS_HANDSHAKE_TIMEOUT,
        PAIRING_LEASE,
        MAX_LAN_CONNECTIONS,
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;
    use tokio_rustls::rustls::{AlertDescription, ClientConfig, HandshakeKind, RootCertStore};
    use tokio_rustls::{TlsConnector, client, rustls};
    use tokio_stream::StreamExt;
    use tonic::Status;
    use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
    use tonic_health::pb::HealthCheckRequest;
    use tonic_health::pb::health_client::HealthClient;

    use super::*;
    use tonic::codegen::http;

    struct SilentRelay;

    #[tonic::async_trait]
    impl wire::relay_service_server::RelayService for SilentRelay {
        type RelayStream = std::pin::Pin<
            Box<dyn Stream<Item = std::result::Result<wire::RelayEvent, Status>> + Send>,
        >;

        async fn relay(
            &self,
            _request: tonic::Request<tonic::Streaming<wire::RelayRequest>>,
        ) -> std::result::Result<tonic::Response<Self::RelayStream>, Status> {
            // Not Unimplemented: that is what the router says about a service
            // it does not carry, and this test is about telling the two
            // apart.
            Err(Status::aborted("the stand-in relay was reached"))
        }

        async fn deliver(
            &self,
            _request: tonic::Request<wire::RelayDeliverRequest>,
        ) -> std::result::Result<tonic::Response<wire::RelayDeliverResponse>, Status> {
            Err(Status::aborted("the stand-in relay was reached"))
        }

        async fn push(
            &self,
            _request: tonic::Request<wire::RelayPushRequest>,
        ) -> std::result::Result<tonic::Response<wire::RelayPushResponse>, Status> {
            Ok(tonic::Response::new(wire::RelayPushResponse::default()))
        }
    }

    /// No phone attached, and a setting that never changes.
    fn silent_microphone() -> PhoneMicrophoneRpc {
        let (_setting, preference) =
            tokio::sync::watch::channel(aria_settings::Microphone::Automatic);
        PhoneMicrophoneRpc::new(
            crate::daemon::phone::PhoneMicrophone::new(),
            crate::daemon::microphone::admits_phone,
            preference,
            CancellationToken::new(),
        )
    }

    /// Refuses every call, like [`SilentRelay`]: an `Aborted` from it proves
    /// the pairing check passed.
    struct SilentSettings;

    #[tonic::async_trait]
    impl wire::settings_service_server::SettingsService for SilentSettings {
        async fn get(
            &self,
            _request: tonic::Request<wire::GetSettingsRequest>,
        ) -> std::result::Result<tonic::Response<wire::SettingsSnapshot>, Status> {
            Err(Status::aborted("the stand-in settings were reached"))
        }

        async fn update(
            &self,
            _request: tonic::Request<wire::UpdateSettingsRequest>,
        ) -> std::result::Result<tonic::Response<wire::UpdateSettingsResponse>, Status> {
            Err(Status::aborted("the stand-in settings were reached"))
        }

        async fn check(
            &self,
            _request: tonic::Request<wire::CheckSettingsRequest>,
        ) -> std::result::Result<tonic::Response<wire::CheckSettingsResponse>, Status> {
            Err(Status::aborted("the stand-in settings were reached"))
        }

        async fn get_status(
            &self,
            _request: tonic::Request<wire::GetSettingsStatusRequest>,
        ) -> std::result::Result<tonic::Response<wire::GetSettingsStatusResponse>, Status> {
            Err(Status::aborted("the stand-in settings were reached"))
        }
    }

    /// Real sockets keep tokio's paused clock from advancing, so the
    /// timeout and lease tests run on the wall clock with short bounds.
    const SHORT: Duration = Duration::from_millis(200);

    /// A self-signed client certificate, the kind the phone app mints.
    struct Phone {
        certificate_pem: String,
        key_pem: String,
        fingerprint: [u8; 32],
    }

    impl Phone {
        fn mint() -> Self {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = rcgen::IsCa::ExplicitNoCa;
            params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
            let key = rcgen::KeyPair::generate().unwrap();
            let certificate = params.self_signed(&key).unwrap();
            Self {
                certificate_pem: certificate.pem(),
                key_pem: key.serialize_pem(),
                fingerprint: crate::daemon::relay::fingerprint(certificate.der()),
            }
        }

        fn identity(&self) -> Identity {
            Identity::from_pem(&self.certificate_pem, &self.key_pem)
        }
    }

    /// The LAN port on loopback: stand-in services behind the real TLS and
    /// pairing checks.
    struct Lan {
        address: std::net::SocketAddr,
        pairing: Pairing,
        stop: CancellationToken,
        serving: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
        _directory: tempfile::TempDir,
    }

    fn material() -> (tempfile::TempDir, Pairing) {
        let directory = tempfile::tempdir().unwrap();
        let pairing = crate::daemon::relay::load_pairing(
            &directory.path().join("pairing.json"),
            "Aria (test)",
        )
        .unwrap();
        (directory, pairing)
    }

    /// Pins `phone` the way Pair does: with a code the Mac issued.
    fn pin(phones: &Phones, phone: &Phone) {
        let (code, _) = phones.issue().unwrap();
        phones.pair(phone.fingerprint, code.raw(), None).unwrap();
    }

    async fn loopback() -> (TcpListener, std::net::SocketAddr) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    fn client(pairing: &Pairing, phone: Option<&Phone>) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(pairing.certificate_pem.as_bytes()).unwrap())
            .unwrap();
        let builder = ClientConfig::builder().with_root_certificates(roots);
        let config = match phone {
            Some(phone) => builder
                .with_client_auth_cert(
                    vec![CertificateDer::from_pem_slice(phone.certificate_pem.as_bytes()).unwrap()],
                    PrivateKeyDer::from_pem_slice(phone.key_pem.as_bytes()).unwrap(),
                )
                .unwrap(),
            None => builder.with_no_client_auth(),
        };
        Arc::new(config)
    }

    /// Shakes hands with `address` and waits for the Mac's verdict. In TLS
    /// 1.3 the client finishes first, so a refusal arrives as an alert on
    /// the first read.
    async fn handshake(
        address: std::net::SocketAddr,
        client: Arc<ClientConfig>,
    ) -> io::Result<client::TlsStream<TcpStream>> {
        let tcp = TcpStream::connect(address).await?;
        let server = ServerName::try_from("aria.local").unwrap();
        let mut stream = TlsConnector::from(client).connect(server, tcp).await?;
        let mut byte = [0u8; 1];
        match tokio::time::timeout(Duration::from_millis(200), stream.read(&mut byte)).await {
            Ok(Ok(0)) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(Ok(_)) => Ok(stream),
            Ok(Err(error)) => Err(error),
            // Accepted: the Mac waits for the HTTP/2 preface.
            Err(_elapsed) => Ok(stream),
        }
    }

    impl Lan {
        async fn start() -> Self {
            let (directory, pairing) = material();
            let (listener, address) = loopback().await;
            let (health, _service) = tonic_health::server::health_reporter();
            let handshake = tls::Handshake::new(&pairing).unwrap();
            let stop = CancellationToken::new();
            let serving = tokio::spawn(
                router(
                    SilentRelay,
                    SilentSettings,
                    silent_microphone(),
                    health,
                    Arc::clone(&pairing.phones),
                )
                .serve_with_incoming_shutdown(
                    incoming(listener, handshake),
                    stop.clone().cancelled_owned(),
                ),
            );
            Self {
                address,
                pairing,
                stop,
                serving,
                _directory: directory,
            }
        }

        /// The alert a refused handshake ends in.
        async fn refusal(&self, phone: Option<&Phone>) -> Option<AlertDescription> {
            let error = handshake(self.address, client(&self.pairing, phone))
                .await
                .err()?;
            match error.get_ref()?.downcast_ref::<rustls::Error>()? {
                rustls::Error::AlertReceived(alert) => Some(*alert),
                _ => None,
            }
        }

        async fn connect(&self, phone: &Phone) -> Channel {
            let tls = ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&self.pairing.certificate_pem))
                .domain_name("aria.local")
                .identity(phone.identity());
            Endpoint::from_shared(format!("https://{}", self.address))
                .unwrap()
                .tls_config(tls)
                .unwrap()
                .connect()
                .await
                .unwrap()
        }

        async fn stop(self) {
            self.stop.cancel();
            self.serving.await.unwrap().unwrap();
        }
    }

    async fn health(channel: &Channel) -> Result<(), Status> {
        HealthClient::new(channel.clone())
            .check(HealthCheckRequest::default())
            .await
            .map(drop)
    }

    async fn relay(channel: &Channel) -> tonic::Code {
        wire::relay_service_client::RelayServiceClient::new(channel.clone())
            .relay(tokio_stream::empty())
            .await
            .expect_err("the stand-in relay refuses every stream")
            .code()
    }

    async fn deliver(channel: &Channel) -> tonic::Code {
        wire::relay_service_client::RelayServiceClient::new(channel.clone())
            .deliver(wire::RelayDeliverRequest::default())
            .await
            .expect_err("the stand-in relay refuses every call")
            .code()
    }

    async fn settings(channel: &Channel) -> tonic::Code {
        wire::settings_service_client::SettingsServiceClient::new(channel.clone())
            .get(wire::GetSettingsRequest::default())
            .await
            .expect_err("the stand-in settings refuse every call")
            .code()
    }

    /// An empty stream: once past the pairing check, it fails for want of
    /// an offer.
    async fn microphone(channel: &Channel) -> tonic::Code {
        wire::phone_microphone_service_client::PhoneMicrophoneServiceClient::new(channel.clone())
            .attach(tokio_stream::empty())
            .await
            .expect_err("an empty stream offers nothing")
            .code()
    }

    async fn pair(channel: &Channel, code: &str) -> Result<(), Status> {
        wire::pairing_service_client::PairingServiceClient::new(channel.clone())
            .pair(wire::PairRequest {
                code: code.to_owned(),
                hardware_model: String::new(),
            })
            .await
            .map(drop)
    }

    async fn pair_watch(channel: &Channel, watch: &Phone) -> Result<(), Status> {
        wire::watch_pairing_service_client::WatchPairingServiceClient::new(channel.clone())
            .pair_watch(wire::PairWatchRequest {
                fingerprint: watch.fingerprint.to_vec(),
                hardware_model: "Watch7,1".to_owned(),
            })
            .await
            .map(drop)
    }

    /// One call to `method` with an empty message, which each handler decodes
    /// as its default request. Server-streaming methods open the stream and
    /// drop it immediately so long-lived streams such as `Health/Watch` do not
    /// hang waiting for EOF.
    async fn call(channel: &Channel, method: &RpcMethod) -> Result<(), Status> {
        let mut grpc = tonic::client::Grpc::new(channel.clone());
        grpc.ready().await.expect("the channel is ready");
        let path = tonic::codegen::http::uri::PathAndQuery::try_from(method.path.as_str())
            .expect("descriptor RPC path must be a valid URI path");
        if method.server_streaming {
            grpc.server_streaming::<(), (), _>(
                tonic::Request::new(()),
                path,
                tonic_prost::ProstCodec::default(),
            )
            .await
            .map(drop)
        } else {
            grpc.unary::<(), (), _>(
                tonic::Request::new(()),
                path,
                tonic_prost::ProstCodec::default(),
            )
            .await
            .map(drop)
        }
    }

    async fn served(channel: &Channel, method: &RpcMethod) -> bool {
        !matches!(call(channel, method).await, Err(status) if status.code() == tonic::Code::Unimplemented)
    }

    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    struct RpcMethod {
        path: String,
        server_streaming: bool,
    }

    /// Every RPC method compiled into the daemon, health, and reflection
    /// descriptors, so a new service or method is probed automatically.
    fn every_rpc_method() -> Vec<RpcMethod> {
        use prost::Message;

        let mut methods = std::collections::BTreeSet::new();
        for encoded in [
            super::super::FILE_DESCRIPTOR_SET,
            tonic_health::pb::FILE_DESCRIPTOR_SET,
            tonic_reflection::pb::v1::FILE_DESCRIPTOR_SET,
            tonic_reflection::pb::v1alpha::FILE_DESCRIPTOR_SET,
        ] {
            let set = prost_types::FileDescriptorSet::decode(encoded)
                .expect("compiled descriptor set must decode");
            for file in &set.file {
                let package = file.package();
                for service in &file.service {
                    let service_name = service.name();
                    for method in &service.method {
                        let path = format!("/{package}.{service_name}/{}", method.name());
                        methods.insert(RpcMethod {
                            path,
                            server_streaming: method.server_streaming(),
                        });
                    }
                }
            }
        }
        assert!(
            !methods.is_empty(),
            "descriptor sets must contain daemon services"
        );
        methods.into_iter().collect()
    }

    #[tokio::test]
    async fn the_lan_serves_exactly_six_services() {
        let lan = Lan::start().await;
        let phone = Phone::mint();
        pin(&lan.pairing.phones, &phone);
        let channel = lan.connect(&phone).await;

        let mut reached = Vec::new();
        for method in every_rpc_method() {
            if served(&channel, &method).await {
                reached.push(method.path);
            }
        }

        assert_eq!(
            reached,
            [
                "/aria.daemon.v1.PairingService/Pair",
                "/aria.daemon.v1.PhoneMicrophoneService/Attach",
                "/aria.daemon.v1.RelayService/Deliver",
                "/aria.daemon.v1.RelayService/Push",
                "/aria.daemon.v1.RelayService/Relay",
                "/aria.daemon.v1.SettingsService/Check",
                "/aria.daemon.v1.SettingsService/Get",
                "/aria.daemon.v1.SettingsService/GetStatus",
                "/aria.daemon.v1.SettingsService/Update",
                "/aria.daemon.v1.WatchPairingService/PairWatch",
                "/grpc.health.v1.Health/Check",
                "/grpc.health.v1.Health/Watch",
            ]
        );
        lan.stop().await;
    }

    /// A Watch learns nothing of what the LAN carries: every path but
    /// `Push` is refused the same way, served or not.
    #[tokio::test]
    async fn a_watch_reaches_push_and_nothing_else() {
        let lan = Lan::start().await;
        let (phone, watch) = (Phone::mint(), Phone::mint());
        pin(&lan.pairing.phones, &phone);
        pair_watch(&lan.connect(&phone).await, &watch)
            .await
            .expect("a paired phone pairs its Watch");
        let channel = lan.connect(&watch).await;

        let mut answered = Vec::new();
        for method in every_rpc_method() {
            let code = match call(&channel, &method).await {
                Ok(()) => tonic::Code::Ok,
                Err(status) => status.code(),
            };
            if code != tonic::Code::PermissionDenied {
                answered.push((method.path, code));
            }
        }
        assert_eq!(
            answered,
            [(
                "/aria.daemon.v1.RelayService/Push".to_owned(),
                tonic::Code::Ok
            )]
        );
        let pushed = push_as_grpc_web(&channel).await;
        let trailers = String::from_utf8_lossy(&pushed.body()[10..]).into_owned();
        assert!(trailers.contains("grpc-status:0"), "{trailers}");

        let another = Phone::mint();
        let refused = pair_watch(&channel, &another)
            .await
            .expect_err("a Watch pairs no Watch");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied);
        assert!(!lan.pairing.phones.contains(&another.fingerprint));
        lan.stop().await;
    }

    #[tokio::test]
    async fn a_phone_reaches_the_lan_only_once_paired() {
        let lan = Lan::start().await;
        let phone = Phone::mint();

        let plaintext = Endpoint::from_shared(format!("http://{}", lan.address))
            .unwrap()
            .connect()
            .await;
        let refused = match plaintext {
            Err(_) => true,
            Ok(channel) => health(&channel).await.is_err(),
        };
        assert!(refused, "a plaintext client must not be served");
        assert_eq!(
            lan.refusal(None).await,
            Some(AlertDescription::CertificateRequired),
            "no certificate, no handshake"
        );
        assert_eq!(
            lan.refusal(Some(&phone)).await,
            Some(AlertDescription::AccessDenied),
            "an unpaired phone gets no handshake while no code is live"
        );

        let (code, _) = lan.pairing.phones.issue().unwrap();
        let channel = lan.connect(&phone).await;
        let unpaired = health(&channel)
            .await
            .expect_err("health is for paired phones");
        assert_eq!(unpaired.code(), tonic::Code::Unauthenticated);
        assert_eq!(
            crate::ipc::protocol::rpc_failure(&unpaired).unwrap().code,
            aria_settings::rpc::RpcErrorCode::Unauthenticated
        );
        assert_eq!(relay(&channel).await, tonic::Code::Unauthenticated);
        assert_eq!(deliver(&channel).await, tonic::Code::Unauthenticated);
        assert_eq!(settings(&channel).await, tonic::Code::Unauthenticated);
        assert_eq!(microphone(&channel).await, tonic::Code::Unauthenticated);
        let watch = pair_watch(&channel, &Phone::mint())
            .await
            .expect_err("only a paired phone pairs a Watch");
        assert_eq!(watch.code(), tonic::Code::Unauthenticated);

        let wrong = pair(&channel, &"0".repeat(32))
            .await
            .expect_err("a wrong code must not pair");
        assert_eq!(
            crate::ipc::protocol::rpc_failure(&wrong).unwrap().code,
            aria_settings::rpc::RpcErrorCode::Unauthenticated
        );
        pair(&channel, code.raw())
            .await
            .expect("the live code should pair");
        assert_eq!(relay(&channel).await, tonic::Code::Aborted);
        assert_eq!(deliver(&channel).await, tonic::Code::Aborted);
        assert_eq!(settings(&channel).await, tonic::Code::Aborted);
        assert_eq!(microphone(&channel).await, tonic::Code::InvalidArgument);
        let reused = pair(&channel, code.raw())
            .await
            .expect_err("a used code must not pair again");
        assert_eq!(reused.code(), tonic::Code::Unauthenticated);

        health(&lan.connect(&phone).await)
            .await
            .expect("a paired phone reaches health on a fresh connection");
        assert_eq!(
            lan.refusal(Some(&Phone::mint())).await,
            Some(AlertDescription::AccessDenied),
            "pairing one phone opens nothing for the next"
        );
        lan.stop().await;
    }

    async fn push_as_grpc_web(channel: &Channel) -> http::Response<Vec<u8>> {
        use http_body_util::BodyExt;
        use prost::Message;
        use tonic::codegen::Service;

        let message = wire::RelayPushRequest {
            recording_id: b"wrist".to_vec(),
            audio: vec![1, 0],
            ..Default::default()
        }
        .encode_to_vec();
        let length = u32::try_from(message.len()).unwrap().to_be_bytes();
        let frame = [&[0], &length[..], &message].concat();
        let request = http::Request::post("/aria.daemon.v1.RelayService/Push")
            .header(http::header::CONTENT_TYPE, "application/grpc-web+proto")
            .body(tonic::body::Body::new(http_body_util::Full::new(
                tonic::codegen::Bytes::from(frame),
            )))
            .unwrap();
        let mut channel = channel.clone();
        std::future::poll_fn(|cx| channel.poll_ready(cx))
            .await
            .unwrap();
        let (parts, body) = channel.call(request).await.unwrap().into_parts();
        let body = body.collect().await.unwrap().to_bytes().to_vec();
        http::Response::from_parts(parts, body)
    }

    /// The answer is the response's data frame, then its trailers in a frame
    /// of their own. A refusal carries its status in the headers instead.
    #[tokio::test]
    async fn a_paired_phone_reaches_push_over_grpc_web() {
        let lan = Lan::start().await;
        let phone = Phone::mint();
        pin(&lan.pairing.phones, &phone);

        let answered = push_as_grpc_web(&lan.connect(&phone).await).await;

        assert_eq!(answered.status(), http::StatusCode::OK);
        assert_eq!(
            answered.headers()[http::header::CONTENT_TYPE],
            "application/grpc-web+proto"
        );
        let body = answered.body();
        assert_eq!(body[..5], [0, 0, 0, 0, 0], "an empty response message");
        assert_eq!(body[5], 0x80, "then the trailers frame");
        let trailers = String::from_utf8_lossy(&body[10..]);
        assert!(trailers.contains("grpc-status:0"), "{trailers}");

        let stranger = Phone::mint();
        lan.pairing.phones.issue().unwrap();
        let refused = push_as_grpc_web(&lan.connect(&stranger).await).await;
        assert_eq!(refused.headers()["grpc-status"], "16", "unpaired");
        assert_eq!(
            refused.headers()[http::header::CONTENT_TYPE],
            "application/grpc-web+proto"
        );
        lan.stop().await;
    }

    /// A resumed session would skip the verifier.
    #[tokio::test]
    async fn every_handshake_is_a_full_one() {
        let lan = Lan::start().await;
        let phone = Phone::mint();
        pin(&lan.pairing.phones, &phone);
        let client = client(&lan.pairing, Some(&phone));

        for _ in 0..2 {
            let stream = handshake(lan.address, Arc::clone(&client)).await.unwrap();
            assert_eq!(
                stream.get_ref().1.handshake_kind(),
                Some(HandshakeKind::Full)
            );
        }
        lan.stop().await;
    }

    /// A silent TCP client holds its slot only until the handshake times out.
    #[tokio::test]
    async fn a_stalled_handshake_frees_its_slot_at_the_timeout() {
        let (_directory, pairing) = material();
        let phone = Phone::mint();
        pin(&pairing.phones, &phone);
        let (listener, address) = loopback().await;
        let mut incoming = Box::pin(tls::Handshake::new(&pairing).unwrap().secured(
            connections::admitted(listener, 1),
            SHORT,
            SHORT,
            1,
        ));

        let mut silent = TcpStream::connect(address).await.unwrap();
        let mut byte = [0u8; 1];
        tokio::select! {
            _ = incoming.next() => panic!("a silent client shook no hands"),
            read = silent.read(&mut byte) => assert_eq!(read.unwrap(), 0, "closed at the timeout"),
        }

        let shaking = tokio::spawn(handshake(address, client(&pairing, Some(&phone))));
        let _admitted = incoming
            .next()
            .await
            .unwrap()
            .expect("the freed slot admits the next phone");
        shaking.await.unwrap().unwrap();
    }

    /// A connection admitted on a code closes at its lease. A paired one
    /// lasts until its phone is revoked, and the phone gets no new one.
    #[tokio::test]
    async fn a_connection_ends_with_its_lease_or_when_its_phone_is_revoked() {
        let (_directory, pairing) = material();
        let (listener, address) = loopback().await;
        let paired = Phone::mint();
        pin(&pairing.phones, &paired);
        pairing.phones.issue().unwrap();
        let mut incoming = Box::pin(tls::Handshake::new(&pairing).unwrap().secured(
            connections::admitted(listener, 1),
            SHORT,
            SHORT,
            1,
        ));
        let mut byte = [0u8; 1];

        let shaking = tokio::spawn(handshake(address, client(&pairing, Some(&Phone::mint()))));
        let mut stranger = incoming.next().await.unwrap().unwrap();
        let _stranger_client = shaking.await.unwrap().unwrap();
        let closed = stranger
            .read(&mut byte)
            .await
            .expect_err("the lease ends it");
        assert_eq!(closed.kind(), io::ErrorKind::TimedOut);
        drop(stranger);

        let shaking = tokio::spawn(handshake(address, client(&pairing, Some(&paired))));
        let mut phone = incoming.next().await.unwrap().unwrap();
        let _phone_client = shaking.await.unwrap().unwrap();
        let open = tokio::time::timeout(SHORT * 2, phone.read(&mut byte)).await;
        assert!(open.is_err(), "a paired phone's connection has no lease");

        pairing.phones.revoke_all().unwrap();
        let revoked = tokio::time::timeout(SHORT, phone.read(&mut byte))
            .await
            .expect("revoking ends the connection at once")
            .expect_err("revoking ends the connection");
        assert_eq!(revoked.kind(), io::ErrorKind::ConnectionAborted);
        drop(phone);

        let refused = tokio::select! {
            shaken = handshake(address, client(&pairing, Some(&paired))) => shaken,
            _ = incoming.next() => panic!("a revoked phone shook hands"),
        };
        assert!(refused.is_err(), "a revoked phone gets no new connection");
    }

    #[tokio::test]
    async fn revoking_one_phone_leaves_the_other_connected() {
        let (_directory, pairing) = material();
        let (listener, address) = loopback().await;
        let (revoked, kept) = (Phone::mint(), Phone::mint());
        pin(&pairing.phones, &revoked);
        pin(&pairing.phones, &kept);
        let mut incoming = Box::pin(tls::Handshake::new(&pairing).unwrap().secured(
            connections::admitted(listener, 2),
            SHORT,
            SHORT,
            2,
        ));
        let mut byte = [0u8; 1];
        let mut connect = async |phone: &Phone| {
            let shaking = tokio::spawn(handshake(address, client(&pairing, Some(phone))));
            let connection = incoming.next().await.unwrap().unwrap();
            (connection, shaking.await.unwrap().unwrap())
        };
        let (mut revoked_connection, _revoked_client) = connect(&revoked).await;
        let (mut kept_connection, _kept_client) = connect(&kept).await;

        pairing.phones.revoke(&revoked.fingerprint).unwrap();

        let ended = tokio::time::timeout(SHORT, revoked_connection.read(&mut byte))
            .await
            .expect("revoking ends the connection at once")
            .expect_err("revoking ends the connection");
        assert_eq!(ended.kind(), io::ErrorKind::ConnectionAborted);
        let open = tokio::time::timeout(SHORT * 2, kept_connection.read(&mut byte)).await;
        assert!(open.is_err(), "the other phone stays connected");
    }

    /// A phone can pair on the connection a code let it in on, so a revoke
    /// ends that connection too, before its lease does.
    #[tokio::test]
    async fn a_revoke_ends_a_connection_admitted_on_a_code() {
        let (_directory, pairing) = material();
        let (listener, address) = loopback().await;
        pairing.phones.issue().unwrap();
        let mut incoming = Box::pin(tls::Handshake::new(&pairing).unwrap().secured(
            connections::admitted(listener, 1),
            SHORT,
            Duration::from_secs(60),
            1,
        ));
        let mut byte = [0u8; 1];
        let shaking = tokio::spawn(handshake(address, client(&pairing, Some(&Phone::mint()))));
        let mut admitted = incoming.next().await.unwrap().unwrap();
        let _client = shaking.await.unwrap().unwrap();

        pairing.phones.revoke_all().unwrap();

        let revoked = tokio::time::timeout(SHORT, admitted.read(&mut byte))
            .await
            .expect("revoking ends the connection before its lease")
            .expect_err("revoking ends the connection");
        assert_eq!(revoked.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[tokio::test]
    async fn a_watch_connection_ends_when_it_loses_its_pin() {
        type Unpin = fn(&Phones, &Phone, &Phone);
        let rows: [(&str, Unpin); 2] = [
            ("replaced", |phones, phone, _watch| {
                let next = Phone::mint().fingerprint;
                phones.pair_watch(&phone.fingerprint, next, None).unwrap();
            }),
            ("its phone revoked", |phones, phone, _watch| {
                phones.revoke(&phone.fingerprint).unwrap();
            }),
        ];
        for (label, unpin) in rows {
            let (_directory, pairing) = material();
            let (listener, address) = loopback().await;
            let (phone, watch) = (Phone::mint(), Phone::mint());
            pin(&pairing.phones, &phone);
            pairing
                .phones
                .pair_watch(&phone.fingerprint, watch.fingerprint, None)
                .unwrap();
            let mut incoming = Box::pin(tls::Handshake::new(&pairing).unwrap().secured(
                connections::admitted(listener, 1),
                SHORT,
                SHORT,
                1,
            ));
            let mut byte = [0u8; 1];
            let shaking = tokio::spawn(handshake(address, client(&pairing, Some(&watch))));
            let mut connection = incoming.next().await.unwrap().unwrap();
            let _client = shaking.await.unwrap().unwrap();
            let open = tokio::time::timeout(SHORT * 2, connection.read(&mut byte)).await;
            assert!(
                open.is_err(),
                "{label}: a paired Watch's connection has no lease"
            );

            unpin(&pairing.phones, &phone, &watch);

            let ended = tokio::time::timeout(SHORT, connection.read(&mut byte))
                .await
                .expect("losing the pin ends the connection at once")
                .expect_err("losing the pin ends the connection");
            assert_eq!(ended.kind(), io::ErrorKind::ConnectionAborted, "{label}");
            drop(connection);
            let refused = tokio::select! {
                shaken = handshake(address, client(&pairing, Some(&watch))) => shaken,
                _ = incoming.next() => panic!("{label}: an unpinned Watch shook hands"),
            };
            assert!(
                refused.is_err(),
                "{label}: an unpinned Watch gets no connection"
            );
        }
    }

    #[tokio::test]
    async fn a_paired_phone_reaches_nothing_from_the_unix_socket() {
        let lan = Lan::start().await;
        let phone = Phone::mint();
        pin(&lan.pairing.phones, &phone);
        let channel = lan.connect(&phone).await;

        let history = wire::history_service_client::HistoryServiceClient::new(channel.clone())
            .list(wire::ListHistoryRequest {
                section: None,
                query: String::new(),
                before_id: None,
                limit: 10,
                collapse_chats: false,
            })
            .await
            .expect_err("history must not be reachable over TCP");
        let stats = wire::stats_service_client::StatsServiceClient::new(channel.clone())
            .get(wire::GetStatsRequest {})
            .await
            .expect_err("stats must not be reachable over TCP");
        let issued =
            wire::pairing_admin_service_client::PairingAdminServiceClient::new(channel.clone())
                .issue_invite(wire::IssueInviteRequest {})
                .await
                .expect_err("issuing codes must not be reachable over TCP");
        // The likeliest regression, and the worst: reflection would hand a
        // stranger the shape of every service the unix socket carries.
        let reflection =
            tonic_reflection::pb::v1::server_reflection_client::ServerReflectionClient::new(
                channel,
            )
            .server_reflection_info(tokio_stream::empty())
            .await
            .expect_err("reflection must not be reachable over TCP");
        for status in [history, stats, issued, reflection] {
            assert_eq!(status.code(), tonic::Code::Unimplemented);
        }
        lan.stop().await;
    }

    /// A taken port leaves the relay off, and with it PairingAdminService: a code
    /// issued then would be one no phone could redeem.
    #[tokio::test]
    async fn a_taken_port_leaves_pairing_admin_unregistered() {
        let directory = tempfile::tempdir().expect("a temporary directory should be created");
        let pairing = crate::daemon::relay::load_pairing(
            &directory.path().join("pairing.json"),
            "Aria (test)",
        )
        .expect("pairing material should mint");
        let taken = TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))
            .await
            .expect("an ephemeral port should bind");
        let port = taken
            .local_addr()
            .expect("the port should be readable")
            .port();
        let (relay_health, _service) = tonic_health::server::health_reporter();
        let (health, _service) = tonic_health::server::health_reporter();
        let router = router(
            SilentRelay,
            SilentSettings,
            silent_microphone(),
            relay_health,
            Arc::clone(&pairing.phones),
        );
        let handshake =
            tls::Handshake::new(&pairing).expect("the minted certificate should be usable");
        let admin = PairingAdminRpc::new(
            Arc::clone(&pairing.phones),
            "Aria (test)".to_owned(),
            pairing.certificate_fingerprint,
        );

        let lan = bind(
            router,
            handshake,
            port,
            admin,
            &pairing.certificate_fingerprint,
            &health,
        )
        .await;

        assert!(lan.bound.is_none(), "a taken port must not serve a relay");
        assert!(lan.advert.is_none());
        assert!(lan.admin.is_none(), "no relay, no codes to issue for it");
    }
}
