//! Facts about the daemon process itself.

use tonic::{Request, Response, Status};

use super::super::executable::Executable;
use crate::ipc::wire;

#[derive(Clone)]
pub(in crate::daemon) struct DaemonRpc {
    executable: Option<Executable>,
}

impl DaemonRpc {
    pub(in crate::daemon) fn new(executable: Option<Executable>) -> Self {
        Self { executable }
    }
}

#[tonic::async_trait]
impl wire::daemon_service_server::DaemonService for DaemonRpc {
    async fn get_status(
        &self,
        _request: Request<wire::GetDaemonStatusRequest>,
    ) -> Result<Response<wire::GetDaemonStatusResponse>, Status> {
        const METHOD: &str = "DaemonService/GetStatus";
        let state = self.executable.as_ref().and_then(Executable::state);
        let response = wire::GetDaemonStatusResponse::from(state);
        super::served(METHOD);
        Ok(Response::new(response))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::testing::HostedDaemon;
    use super::*;

    #[test]
    fn a_daemon_reports_the_program_it_started_from_as_current() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let client = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the client runtime builds");

        let state = client.block_on(async {
            wire::daemon_service_client::DaemonServiceClient::new(daemon.channel().await)
                .get_status(wire::GetDaemonStatusRequest {})
                .await
                .expect("the unix socket serves the status")
                .into_inner()
                .executable()
        });
        daemon.stop();

        assert_eq!(state, wire::ExecutableState::Current);
    }
}
