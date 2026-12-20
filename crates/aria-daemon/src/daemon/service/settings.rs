//! The settings service: read and revision-checked update.

use tokio::sync::watch;
use tonic::{Request, Response, Status};

use crate::ipc::protocol::supports_assistant;
use crate::ipc::wire;
use aria_settings::config::AssistantId;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{SettingsPatch, SettingsSnapshot, SettingsStatus, UpdateResult};

use super::super::settings::SettingsHandle;
use super::invalid_request;

/// A project vocabulary change reaches the vocabulary runtime through the
/// settings cache's watch, the same way a hand edit does.
#[derive(Clone)]
pub(in crate::daemon) struct SettingsRpc {
    settings: SettingsHandle,
    status: watch::Receiver<SettingsStatus>,
}

impl SettingsRpc {
    pub(in crate::daemon) fn new(
        settings: SettingsHandle,
        status: watch::Receiver<SettingsStatus>,
    ) -> Self {
        Self { settings, status }
    }
}

fn require_support(method: &'static str, ids: &[i32], id: AssistantId) -> Result<(), Status> {
    if supports_assistant(ids, id) {
        return Ok(());
    }
    // Omitting the selection makes older clients send asks to their default.
    Err(super::failed(
        method,
        RpcFailure::new(
            RpcErrorCode::Unsupported,
            format!(
                "Update Aria to use the selected assistant, {}.",
                id.display_name()
            ),
        ),
    ))
}

fn project(
    method: &'static str,
    ids: &[i32],
    snapshot: &mut SettingsSnapshot,
) -> Result<(), Status> {
    require_support(method, ids, snapshot.settings.resolve_assistant_id())?;
    snapshot
        .settings
        .assistant_models
        .retain(|&id, _| supports_assistant(ids, id));
    Ok(())
}

#[tonic::async_trait]
impl wire::settings_service_server::SettingsService for SettingsRpc {
    async fn get(
        &self,
        request: Request<wire::GetSettingsRequest>,
    ) -> Result<Response<wire::SettingsSnapshot>, Status> {
        const METHOD: &str = "SettingsService/Get";
        match self.settings.get().await {
            Ok(mut snapshot) => {
                project(
                    METHOD,
                    &request.get_ref().supported_assistant_ids,
                    &mut snapshot,
                )?;
                super::served(METHOD);
                Ok(Response::new((&snapshot).into()))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }

    async fn update(
        &self,
        request: Request<wire::UpdateSettingsRequest>,
    ) -> Result<Response<wire::UpdateSettingsResponse>, Status> {
        const METHOD: &str = "SettingsService/Update";
        let mut request = request.into_inner();
        let ids = std::mem::take(&mut request.supported_assistant_ids);
        let (expected_revision, patch) = <(u64, SettingsPatch)>::try_from(request)
            .map_err(|error| invalid_request(METHOD, &error))?;
        // Check before writing. The revision check catches a concurrent change.
        if !AssistantId::ALL
            .iter()
            .all(|&id| supports_assistant(&ids, id))
        {
            let mut current = self
                .settings
                .get()
                .await
                .map_err(|e| super::failed(METHOD, &e))?;
            project(METHOD, &ids, &mut current)?;
            if current.revision != expected_revision {
                super::served(METHOD);
                return Ok(Response::new(UpdateResult::Conflict(current).into()));
            }
            if let Some(id) = patch.assistant_id {
                require_support(METHOD, &ids, id)?;
            }
        }
        match self.settings.update(expected_revision, patch).await {
            Ok(mut update) => {
                let (UpdateResult::Updated { snapshot, .. } | UpdateResult::Conflict(snapshot)) =
                    &mut update;
                project(METHOD, &ids, snapshot)?;
                super::served(METHOD);
                Ok(Response::new(update.into()))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }

    async fn check(
        &self,
        request: Request<wire::CheckSettingsRequest>,
    ) -> Result<Response<wire::CheckSettingsResponse>, Status> {
        const METHOD: &str = "SettingsService/Check";
        let patch = SettingsPatch::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        match self.settings.check(patch).await {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::CheckSettingsResponse {}))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }

    async fn get_status(
        &self,
        _request: Request<wire::GetSettingsStatusRequest>,
    ) -> Result<Response<wire::GetSettingsStatusResponse>, Status> {
        const METHOD: &str = "SettingsService/GetStatus";
        let response = wire::GetSettingsStatusResponse::from(&*self.status.borrow());
        super::served(METHOD);
        Ok(Response::new(response))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::daemon::DaemonEvent;
    use crate::daemon::testing::HostedDaemon;
    use crate::ipc::ClientError;
    use aria_settings::Position;
    use aria_settings::rpc::RpcErrorCode;
    use aria_settings::{SettingsPatch, UpdateResult};

    const INVALID: &str = "[memory]\nenabled = maybe\n";

    #[test]
    fn a_daemon_start_writes_the_schema_beside_the_settings() {
        let daemon = HostedDaemon::configured(|_| String::new());

        assert!(
            daemon
                .settings_path()
                .with_file_name("settings.schema.json")
                .is_file()
        );
    }

    /// Nothing is written over an edit in progress, and the client
    /// learns where the fault is.
    #[test]
    fn a_write_over_an_invalid_file_is_refused_with_its_place() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let session = daemon.session();
        let before = session.get_settings().expect("readable");
        std::fs::write(daemon.settings_path(), INVALID).expect("a hand edit");

        let refused = session
            .update_settings(
                before.revision,
                SettingsPatch {
                    mute_sound: Some(true),
                    ..Default::default()
                },
            )
            .expect_err("an invalid file is never written over");

        let ClientError::Rpc(failure) = refused else {
            panic!("{refused}");
        };
        assert_eq!(failure.code, RpcErrorCode::SettingsInvalid);
        assert_eq!(
            failure.settings_position,
            Some(Position {
                line: 2,
                column: 11
            })
        );
        assert_eq!(
            std::fs::read_to_string(daemon.settings_path()).expect("read"),
            INVALID
        );
        drop(session);
        daemon.stop();
    }

    /// The poll thread's reload reaches every subscriber without a request.
    #[test]
    fn a_hand_edit_reaches_subscribers_as_a_status() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let session = daemon.session();
        let events = session.events().expect("a subscriber");
        let (sender, received) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || {
            for event in events {
                if let Ok(DaemonEvent::Settings(status)) = event {
                    let _ = sender.send(status);
                    return;
                }
            }
        });
        std::fs::write(daemon.settings_path(), INVALID).expect("a hand edit");

        let pushed = received
            .recv_timeout(Duration::from_secs(5))
            .expect("the status arrives within the poll");

        let fault = pushed.fault.expect("a fault");
        assert_eq!(
            fault.position,
            Some(Position {
                line: 2,
                column: 11
            })
        );
        assert_eq!(
            session.settings_status().expect("readable").fault,
            Some(fault)
        );
        drop(session);
        daemon.stop();
        watcher.join().expect("the watcher ends with the stream");
    }

    #[test]
    fn an_update_reaches_every_session_and_a_stale_one_conflicts() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let writer = daemon.session();
        let reader = daemon.session();

        let before = reader.get_settings().expect("settings are readable");
        let patch = SettingsPatch {
            mute_sound: Some(!before.settings.mute_sound),
            ..Default::default()
        };
        let updated = writer
            .update_settings(before.revision, patch.clone())
            .expect("the update is answered");
        let stale = writer
            .update_settings(before.revision, patch)
            .expect("the stale update is answered, not failed");

        let UpdateResult::Updated {
            snapshot: after, ..
        } = updated
        else {
            panic!("the current revision updates");
        };
        assert_eq!(reader.get_settings().expect("readable"), after);
        assert!(matches!(stale, UpdateResult::Conflict(current) if current == after));
        drop((writer, reader));
        daemon.stop();
    }
}
