use tonic::{Request, Response, Status};

use crate::ipc::wire;

use super::super::stats::StatsHandle;

pub(in crate::daemon) struct StatsRpc {
    stats: StatsHandle,
}

impl StatsRpc {
    pub(in crate::daemon) fn new(stats: StatsHandle) -> Self {
        Self { stats }
    }
}

#[tonic::async_trait]
impl wire::stats_service_server::StatsService for StatsRpc {
    async fn get(
        &self,
        _request: Request<wire::GetStatsRequest>,
    ) -> Result<Response<wire::GetStatsResponse>, Status> {
        const METHOD: &str = "StatsService/Get";
        match self.stats.report().await {
            Ok(report) => {
                super::served(METHOD);
                Ok(Response::new(report.into()))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }

    async fn reset(
        &self,
        _request: Request<wire::ResetStatsRequest>,
    ) -> Result<Response<wire::ResetStatsResponse>, Status> {
        const METHOD: &str = "StatsService/Reset";
        match self.stats.reset().await {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::ResetStatsResponse {}))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use aria_voice::stats::DIRECTORY;

    use crate::daemon::testing::{HostedDaemon, client_runtime};
    use crate::ipc::wire;
    use wire::get_stats_response::State;

    #[test]
    fn a_fresh_daemon_has_empty_stats_and_makes_no_file() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let client = client_runtime();

        client.block_on(async {
            let mut stats =
                wire::stats_service_client::StatsServiceClient::new(daemon.channel().await);
            stats.reset(wire::ResetStatsRequest {}).await.unwrap();
            let report = stats.get(wire::GetStatsRequest {}).await.unwrap();
            assert_eq!(
                report.into_inner().state,
                Some(State::Empty(wire::StatsEmpty {}))
            );
        });

        drop(client);
        assert!(!daemon.home().join(DIRECTORY).exists());
        daemon.stop();
    }
}
