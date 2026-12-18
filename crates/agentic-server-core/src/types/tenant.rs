//! Tenant identity for persisted state.
//!
//! Until tenants are modeled explicitly (#107), a verified OIDC principal owns
//! its state and everything else shares the deployment's default tenant. The
//! owning tenant is derived on the server from the verified principal, never
//! from a client-supplied header.

use ring::digest;

use crate::utils::common::lowercase_hex;

/// The tenant that owns state created without a verified principal.
pub const DEFAULT_TENANT_ID: &str = "default_tenant";

/// Mixed into every derivation so a later format change yields new tenant ids.
const DERIVATION_TAG: &str = "agentic-api/tenant/v1";

/// The tenant id of a verified OIDC principal: 64 lowercase hex digits of a
/// SHA-256 digest over the issuer and subject.
///
/// Each field is length-prefixed, so no choice of issuer or subject can make two
/// different principals hash the same input. The digest is opaque: callers never
/// parse it, and no raw credential is stored.
#[must_use]
pub fn principal_tenant_id(issuer: &str, subject: &str) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    let mut field = |value: &str| {
        context.update(&(value.len() as u64).to_be_bytes());
        context.update(value.as_bytes());
    };
    field(DERIVATION_TAG);
    field("oidc");
    field(issuer);
    field(subject);
    lowercase_hex(context.finish().as_ref())
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_TENANT_ID, principal_tenant_id};

    #[test]
    fn derivation_is_stable_and_fixed_length_hex() {
        let first = principal_tenant_id("https://issuer.example", "user-a");
        assert_eq!(first, principal_tenant_id("https://issuer.example", "user-a"));
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(first, DEFAULT_TENANT_ID);
    }

    #[test]
    fn distinct_principals_never_share_a_tenant() {
        let ids = [
            principal_tenant_id("https://issuer.example", "user-a"),
            principal_tenant_id("https://issuer.example", "user-b"),
            principal_tenant_id("https://other.example", "user-a"),
        ];
        for (index, left) in ids.iter().enumerate() {
            for right in &ids[index + 1..] {
                assert_ne!(left, right);
            }
        }
    }

    #[test]
    fn field_boundaries_are_unambiguous() {
        assert_ne!(principal_tenant_id("a", "bc"), principal_tenant_id("ab", "c"));
    }
}
