//! Identity of an `Idempotency-Key` request and of the body it was sent with.
//!
//! A client key names one request within the scope that sent it: the route, the
//! verified principal, and the credential forwarded upstream. Equal keys from two
//! scopes never name the same record, and a client cannot choose another scope.

use ring::digest;

use super::session_id::SessionTenant;
use crate::utils::common::lowercase_hex;

/// Mixed into every derivation so a later format change yields new records.
const SCOPE_TAG: &str = "agentic-api/idempotency-key/v1";

/// An idempotency key within its scope: 64 lowercase hex digits of a SHA-256 digest.
///
/// Each input field is length-prefixed, so no choice of key can make two
/// different (route, tenant, credential, key) tuples hash the same input.
/// The credential is only hashed, never stored.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct IdempotencyScope(String);

impl IdempotencyScope {
    #[must_use]
    pub fn new(route: &str, tenant: SessionTenant<'_>, credential: &[u8], key: &str) -> Self {
        let mut context = digest::Context::new(&digest::SHA256);
        let mut field = |value: &[u8]| {
            context.update(&(value.len() as u64).to_be_bytes());
            context.update(value);
        };
        field(SCOPE_TAG.as_bytes());
        field(route.as_bytes());
        match tenant {
            SessionTenant::Default => field(b"default"),
            SessionTenant::Principal { issuer, subject } => {
                field(b"oidc");
                field(issuer.as_bytes());
                field(subject.as_bytes());
            }
        }
        field(credential);
        field(key.as_bytes());
        Self(lowercase_hex(context.finish().as_ref()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// SHA-256 of the exact request body bytes; a retry must resend the same bytes.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RequestHash(String);

impl RequestHash {
    #[must_use]
    pub fn new(body: &[u8]) -> Self {
        Self(lowercase_hex(digest::digest(&digest::SHA256, body).as_ref()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::{IdempotencyScope, RequestHash, SessionTenant};

    const ROUTE: &str = "/v1/responses";

    #[test]
    fn scope_separates_route_tenant_credential_and_key() {
        let alice = SessionTenant::Principal {
            issuer: "https://issuer.example",
            subject: "alice",
        };
        let base = IdempotencyScope::new(ROUTE, alice, b"Bearer a", "k1");
        assert_eq!(base, IdempotencyScope::new(ROUTE, alice, b"Bearer a", "k1"));
        assert_eq!(base.as_str().len(), 64);
        for other in [
            IdempotencyScope::new(ROUTE, SessionTenant::Default, b"Bearer a", "k1"),
            IdempotencyScope::new(ROUTE, alice, b"Bearer b", "k1"),
            IdempotencyScope::new(ROUTE, alice, b"Bearer a", "k2"),
            IdempotencyScope::new("/v1/messages", alice, b"Bearer a", "k1"),
            // Moving bytes between fields never yields the same scope.
            IdempotencyScope::new(ROUTE, alice, b"Bearer ak", "1"),
        ] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn request_hash_is_over_exact_bytes() {
        assert_eq!(
            RequestHash::new(b"").as_str(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_ne!(RequestHash::new(br#"{"a":1}"#), RequestHash::new(br#"{"a": 1}"#));
    }
}
