//! Pairing a phone: the Mac app shows a one-time code, and the phone
//! presents it to have its certificate pinned. A paired phone then pins its
//! Watch's certificate.

use std::sync::Arc;

use tonic::{Request, Response, Status};

use crate::ipc::wire;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};

use super::super::relay::{HardwareModel, Invite, PairingError, Phones, presented, unpaired};
use aria_primitives::error_chain;

/// Served on the LAN to unpaired phones too: the code is the credential.
pub(in crate::daemon) struct PairingRpc {
    phones: Arc<Phones>,
}

impl PairingRpc {
    pub(in crate::daemon) fn new(phones: Arc<Phones>) -> Self {
        Self { phones }
    }
}

#[tonic::async_trait]
impl wire::pairing_service_server::PairingService for PairingRpc {
    async fn pair(
        &self,
        request: Request<wire::PairRequest>,
    ) -> Result<Response<wire::PairResponse>, Status> {
        const METHOD: &str = "PairingService/Pair";
        let phone = presented(&request);
        let wire::PairRequest {
            code,
            hardware_model,
        } = request.into_inner();
        let Some(phone) = phone else {
            return Err(super::failed(METHOD, &PairingError::CodeRefused));
        };
        // Checked first, so a malformed request leaves the code live.
        let hardware_model = HardwareModel::from_identifier(hardware_model)
            .map_err(|error| crate::daemon::relay::redacted(super::failed(METHOD, &error)))?;
        let phones = Arc::clone(&self.phones);
        super::blocking(METHOD, move || phones.pair(phone, &code, hardware_model))
            .await?
            .map_err(|error| crate::daemon::relay::redacted(super::failed(METHOD, &error)))?;
        super::served(METHOD);
        Ok(Response::new(wire::PairResponse {}))
    }
}

/// Served on the LAN to paired phones only, never their Watches: the LAN's
/// scope sees to that.
pub(in crate::daemon) struct WatchPairingRpc {
    phones: Arc<Phones>,
}

impl WatchPairingRpc {
    pub(in crate::daemon) fn new(phones: Arc<Phones>) -> Self {
        Self { phones }
    }
}

#[tonic::async_trait]
impl wire::watch_pairing_service_server::WatchPairingService for WatchPairingRpc {
    async fn pair_watch(
        &self,
        request: Request<wire::PairWatchRequest>,
    ) -> Result<Response<wire::PairWatchResponse>, Status> {
        const METHOD: &str = "WatchPairingService/PairWatch";
        let Some(phone) = presented(&request) else {
            return Err(unpaired());
        };
        let wire::PairWatchRequest {
            fingerprint,
            hardware_model,
        } = request.into_inner();
        let watch = fingerprint_from_bytes(METHOD, fingerprint)?;
        let hardware_model = HardwareModel::from_identifier(hardware_model)
            .map_err(|error| crate::daemon::relay::redacted(super::failed(METHOD, &error)))?;
        let phones = Arc::clone(&self.phones);
        super::blocking(METHOD, move || {
            phones.pair_watch(&phone, watch, hardware_model)
        })
        .await?
        .map_err(|error| crate::daemon::relay::redacted(super::failed(METHOD, &error)))?;
        super::served(METHOD);
        Ok(Response::new(wire::PairWatchResponse {}))
    }
}

fn fingerprint_from_bytes(method: &'static str, bytes: Vec<u8>) -> Result<[u8; 32], Status> {
    bytes.try_into().map_err(|_| {
        super::failed(
            method,
            RpcFailure::new(
                RpcErrorCode::InvalidRequest,
                "a fingerprint must contain 32 bytes",
            ),
        )
    })
}

/// Served on the unix socket only, and only while the relay runs.
pub(in crate::daemon) struct PairingAdminRpc {
    phones: Arc<Phones>,
    instance: String,
    fingerprint: [u8; 32],
}

impl PairingAdminRpc {
    pub(in crate::daemon) fn new(
        phones: Arc<Phones>,
        instance: String,
        fingerprint: [u8; 32],
    ) -> Self {
        Self {
            phones,
            instance,
            fingerprint,
        }
    }
}

#[tonic::async_trait]
impl wire::pairing_admin_service_server::PairingAdminService for PairingAdminRpc {
    async fn issue_invite(
        &self,
        _request: Request<wire::IssueInviteRequest>,
    ) -> Result<Response<wire::IssueInviteResponse>, Status> {
        const METHOD: &str = "PairingAdminService/IssueInvite";
        let (code, expires_in) = self
            .phones
            .issue()
            .map_err(|error| super::failed(METHOD, &error))?;
        let invite = Invite {
            instance: self.instance.clone(),
            code,
            fingerprint: self.fingerprint,
            expires_in,
            pairing_count: self.phones.pairing_count(),
        };
        let response = wire::IssueInviteResponse::try_from(invite).map_err(|error| {
            super::failed(
                METHOD,
                RpcFailure::new(RpcErrorCode::Internal, error_chain(&error)),
            )
        })?;
        // The Mac app polls this while its pairing pane is open.
        tracing::debug!(method = METHOD, status = "ok", "request served");
        Ok(Response::new(response))
    }

    async fn revoke_phones(
        &self,
        _request: Request<wire::RevokePhonesRequest>,
    ) -> Result<Response<wire::RevokePhonesResponse>, Status> {
        const METHOD: &str = "PairingAdminService/RevokePhones";
        let phones = Arc::clone(&self.phones);
        super::blocking(METHOD, move || phones.revoke_all())
            .await?
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(wire::RevokePhonesResponse {}))
    }

    async fn list_phones(
        &self,
        _request: Request<wire::ListPhonesRequest>,
    ) -> Result<Response<wire::ListPhonesResponse>, Status> {
        const METHOD: &str = "PairingAdminService/ListPhones";
        let response = wire::ListPhonesResponse::from(self.phones.list());
        // The Mac app asks again each time a phone pairs or is revoked.
        tracing::debug!(method = METHOD, status = "ok", "request served");
        Ok(Response::new(response))
    }

    async fn revoke_phone(
        &self,
        request: Request<wire::RevokePhoneRequest>,
    ) -> Result<Response<wire::RevokePhoneResponse>, Status> {
        const METHOD: &str = "PairingAdminService/RevokePhone";
        let fingerprint = fingerprint_from_bytes(METHOD, request.into_inner().fingerprint)?;
        let phones = Arc::clone(&self.phones);
        super::blocking(METHOD, move || phones.revoke(&fingerprint))
            .await?
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(wire::RevokePhoneResponse {}))
    }

    async fn revoke_watch(
        &self,
        request: Request<wire::RevokeWatchRequest>,
    ) -> Result<Response<wire::RevokeWatchResponse>, Status> {
        const METHOD: &str = "PairingAdminService/RevokeWatch";
        let fingerprint = fingerprint_from_bytes(METHOD, request.into_inner().fingerprint)?;
        let phones = Arc::clone(&self.phones);
        super::blocking(METHOD, move || phones.revoke_watch(&fingerprint))
            .await?
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(wire::RevokeWatchResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use wire::pairing_admin_service_server::PairingAdminService;

    use super::*;

    fn admin() -> (
        tempfile::TempDir,
        crate::daemon::relay::Pairing,
        PairingAdminRpc,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let pairing = crate::daemon::relay::load_pairing(
            &directory.path().join("pairing.json"),
            "Aria (test)",
        )
        .unwrap();
        let rpc = PairingAdminRpc::new(
            Arc::clone(&pairing.phones),
            "Aria (test)".to_owned(),
            pairing.certificate_fingerprint,
        );
        (directory, pairing, rpc)
    }

    #[tokio::test]
    async fn issue_invite_reports_the_live_code_and_the_pin() {
        let (_directory, pairing, rpc) = admin();

        let issued = rpc
            .issue_invite(Request::new(wire::IssueInviteRequest {}))
            .await
            .unwrap()
            .into_inner();
        let (live, _) = pairing.phones.issue().unwrap();

        assert_eq!(issued.instance_name, "Aria (test)");
        assert_eq!(issued.code, live.raw());
        assert_eq!(issued.fingerprint, pairing.certificate_fingerprint);
        let expires_in = std::time::Duration::try_from(issued.expires_in.unwrap()).unwrap();
        assert!(expires_in <= std::time::Duration::from_secs(60));
        assert_eq!(issued.pairing_count, 0);

        pairing.phones.pair([1; 32], live.raw(), None).unwrap();
        let reissued = rpc
            .issue_invite(Request::new(wire::IssueInviteRequest {}))
            .await
            .unwrap()
            .into_inner();

        assert_ne!(reissued.code, issued.code);
        assert_eq!(reissued.pairing_count, 1);
    }

    #[tokio::test]
    async fn revoke_phones_unpins_every_phone() {
        let (_directory, pairing, rpc) = admin();
        let (live, _) = pairing.phones.issue().unwrap();
        pairing.phones.pair([1; 32], live.raw(), None).unwrap();

        rpc.revoke_phones(Request::new(wire::RevokePhonesRequest {}))
            .await
            .unwrap();

        assert!(!pairing.phones.contains(&[1; 32]));
    }

    #[tokio::test]
    async fn list_phones_reports_each_phone_with_its_model_and_pair_time() {
        let (_directory, pairing, rpc) = admin();
        let (live, _) = pairing.phones.issue().unwrap();
        pairing
            .phones
            .pair(
                [1; 32],
                live.raw(),
                HardwareModel::from_identifier("iPhone18,1".to_owned()).unwrap(),
            )
            .unwrap();

        let listed = rpc
            .list_phones(Request::new(wire::ListPhonesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .phones;

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].fingerprint, [1; 32]);
        assert_eq!(listed[0].hardware_model, "iPhone18,1");
        assert!(listed[0].pair_time.is_some());
    }

    #[tokio::test]
    async fn revoke_phone_unpins_only_that_phone() {
        let (_directory, pairing, rpc) = admin();
        for fingerprint in [[1; 32], [2; 32]] {
            let (live, _) = pairing.phones.issue().unwrap();
            pairing.phones.pair(fingerprint, live.raw(), None).unwrap();
        }

        rpc.revoke_phone(Request::new(wire::RevokePhoneRequest {
            fingerprint: vec![1; 32],
        }))
        .await
        .unwrap();

        assert!(!pairing.phones.contains(&[1; 32]));
        assert!(pairing.phones.contains(&[2; 32]));
    }

    #[tokio::test]
    async fn revoke_phone_refuses_a_fingerprint_that_is_not_32_bytes() {
        let (_directory, pairing, rpc) = admin();
        let (live, _) = pairing.phones.issue().unwrap();
        pairing.phones.pair([1; 32], live.raw(), None).unwrap();

        let refused = rpc
            .revoke_phone(Request::new(wire::RevokePhoneRequest {
                fingerprint: vec![1; 31],
            }))
            .await
            .unwrap_err();

        let failure = crate::ipc::protocol::rpc_failure(&refused).unwrap();
        assert_eq!(failure.code, RpcErrorCode::InvalidRequest);
        assert!(pairing.phones.contains(&[1; 32]));
    }

    fn pair_with_watch(pairing: &crate::daemon::relay::Pairing) {
        let (live, _) = pairing.phones.issue().unwrap();
        pairing.phones.pair([1; 32], live.raw(), None).unwrap();
        let model = HardwareModel::from_identifier("Watch7,1".to_owned()).unwrap();
        pairing.phones.pair_watch(&[1; 32], [9; 32], model).unwrap();
    }

    #[tokio::test]
    async fn list_phones_reports_each_phones_watch() {
        let (_directory, pairing, rpc) = admin();
        pair_with_watch(&pairing);

        let listed = rpc
            .list_phones(Request::new(wire::ListPhonesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .phones;

        let watch = listed[0].watch.clone().unwrap();
        assert_eq!(watch.fingerprint, [9; 32]);
        assert_eq!(watch.hardware_model, "Watch7,1");
        assert!(watch.pair_time.is_some());
    }

    #[tokio::test]
    async fn revoke_watch_unpins_only_the_watch() {
        let (_directory, pairing, rpc) = admin();
        pair_with_watch(&pairing);

        let refused = rpc
            .revoke_watch(Request::new(wire::RevokeWatchRequest {
                fingerprint: vec![9; 31],
            }))
            .await
            .unwrap_err();
        let failure = crate::ipc::protocol::rpc_failure(&refused).unwrap();
        assert_eq!(failure.code, RpcErrorCode::InvalidRequest);
        rpc.revoke_watch(Request::new(wire::RevokeWatchRequest {
            fingerprint: vec![9; 32],
        }))
        .await
        .unwrap();

        assert!(!pairing.phones.contains(&[9; 32]));
        assert!(pairing.phones.contains(&[1; 32]));
    }
}
