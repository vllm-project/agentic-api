//! Request-rate buckets shared by gateway instances over one persistence database.
//!
//! A bucket follows the generic cell rate algorithm (GCRA): it is the theoretical arrival time of its caller's
//! next request.

use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

use crate::utils::common::tagged_digest;

/// A caller's bucket: the SHA-256 digest of what identifies the caller. The digest is a stable pseudonym, not a
/// secret: an IPv4 address can be recovered by hashing every address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RateLimitBucketKey(String);

impl RateLimitBucketKey {
    /// The key of the caller identified by `components`, each length-prefixed so no two lists share a key.
    #[must_use]
    pub fn from_components(components: &[&[u8]]) -> Self {
        Self(tagged_digest(b"agentic-rate-limit-bucket-v1", components))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A bucket's rate: one request per `interval`, and up to `burst` at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BucketRate {
    pub interval: Duration,
    pub burst: NonZeroU32,
}

/// The outcome of charging one request to a shared bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketCharge {
    /// The request conforms; the bucket's next request is due at `arrival`.
    Admitted { arrival: SystemTime },
    /// The bucket is full: its next request is due at `arrival`, and requests conform again once `arrival` is
    /// within the burst tolerance of the current time.
    Limited { arrival: SystemTime },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_keys_hash_each_component_separately() {
        let key = RateLimitBucketKey::from_components(&[b"principal", b"issuer", b"subject"]);
        assert_eq!(key.as_str().len(), 64);
        assert!(key.as_str().bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            key,
            RateLimitBucketKey::from_components(&[b"principal", b"issuer", b"subject"])
        );
        assert_ne!(
            key,
            RateLimitBucketKey::from_components(&[b"principal", b"issuers", b"ubject"]),
            "moving a byte between components changes the key"
        );
        assert_ne!(
            key,
            RateLimitBucketKey::from_components(&[b"principal", b"issuersubject"])
        );
    }
}
