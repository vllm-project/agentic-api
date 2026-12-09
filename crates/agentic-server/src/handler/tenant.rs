//! The tenant a request's stored state belongs to.
//!
//! A verified OIDC principal owns its responses; requests authenticated with the shared API key, or with
//! authentication disabled, share the default tenant. A client never chooses its tenant.

use agentic_core::types::tenant::{DEFAULT_TENANT_ID, principal_tenant_id};

use crate::auth::AuthenticatedPrincipal;

/// The tenant of `principal`, or the default tenant for an unauthenticated or API-key request.
#[must_use]
pub(crate) fn tenant_for(principal: Option<&AuthenticatedPrincipal>) -> String {
    principal.map_or_else(
        || DEFAULT_TENANT_ID.to_owned(),
        |principal| principal_tenant_id(principal.issuer(), principal.subject()),
    )
}

#[cfg(test)]
mod tests {
    use super::tenant_for;

    use agentic_core::types::tenant::DEFAULT_TENANT_ID;

    #[test]
    fn an_unauthenticated_request_belongs_to_the_default_tenant() {
        assert_eq!(tenant_for(None), DEFAULT_TENANT_ID);
    }
}
