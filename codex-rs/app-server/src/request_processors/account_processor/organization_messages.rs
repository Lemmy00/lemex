//! Compatibility rejection for removed account announcement prompts.
use super::*;
use codex_app_server_protocol::DismissOrganizationMessageParams;

impl AccountRequestProcessor {
    pub(crate) async fn dismiss_organization_message(
        &self,
        _params: DismissOrganizationMessageParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        Err(invalid_request(
            "Organization announcements are unavailable in Lemex.",
        ))
    }
}
