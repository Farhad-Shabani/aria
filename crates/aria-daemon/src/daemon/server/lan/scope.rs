//! What each certificate reaches on the LAN, decided once per request by its
//! path, before any service sees it.

use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::future::{self, Either};
use tonic::Status;
use tonic::body::Body;
use tonic::codegen::http::{self, header};
use tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
use tower::{Layer, Service};

use crate::daemon::relay::{Phones, Pinned, fingerprint, unpaired};
use crate::ipc::wire;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};

#[derive(Clone)]
pub(super) struct Scope {
    phones: Arc<Phones>,
}

impl Scope {
    pub(super) fn new(phones: Arc<Phones>) -> Self {
        Self { phones }
    }
}

impl<S> Layer<S> for Scope {
    type Service = Scoped<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Scoped {
            inner,
            phones: Arc::clone(&self.phones),
        }
    }
}

#[derive(Clone)]
pub(super) struct Scoped<S> {
    inner: S,
    phones: Arc<Phones>,
}

impl<S, B> Service<http::Request<B>> for Scoped<S>
where
    S: Service<http::Request<B>, Response = http::Response<Body>>,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = Either<S::Future, future::Ready<Result<Self::Response, Self::Error>>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let pinned = presented(&request).and_then(|pin| self.phones.pinned(&pin));
        match reaches(pinned, request.uri().path()) {
            Ok(()) => Either::Left(self.inner.call(request)),
            Err(status) => Either::Right(future::ready(Ok(refusal(status, &request)))),
        }
    }
}

fn reaches(pinned: Option<Pinned>, path: &str) -> Result<(), Status> {
    match pinned {
        Some(Pinned::Phone) => Ok(()),
        Some(Pinned::Watch) if names(path, wire::relay_service_server::SERVICE_NAME, "Push") => {
            Ok(())
        }
        Some(Pinned::Watch) => Err(crate::daemon::service::failed(
            "lan",
            RpcFailure::new(
                RpcErrorCode::PermissionDenied,
                "a Watch only sends recordings to the Mac",
            ),
        )),
        None if names(path, wire::pairing_service_server::SERVICE_NAME, "Pair") => Ok(()),
        None => Err(unpaired()),
    }
}

fn names(path: &str, service: &str, method: &str) -> bool {
    path.strip_prefix('/')
        .and_then(|path| path.split_once('/'))
        .is_some_and(|names| names == (service, method))
}

fn presented<B>(request: &http::Request<B>) -> Option<[u8; 32]> {
    let certificates = request
        .extensions()
        .get::<TlsConnectInfo<TcpConnectInfo>>()?
        .peer_certs()?;
    certificates.first().map(|leaf| fingerprint(leaf))
}

/// A gRPC-Web client reads a refusal only under its own content type, as
/// tonic-web answers for the services behind it.
fn refusal<B>(status: Status, request: &http::Request<B>) -> http::Response<Body> {
    let mut response = status.into_http::<Body>();
    if let Some(content_type) = request
        .headers()
        .get(header::CONTENT_TYPE)
        .filter(|content_type| content_type.as_bytes().starts_with(b"application/grpc-web"))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type.clone());
    }
    response
}
