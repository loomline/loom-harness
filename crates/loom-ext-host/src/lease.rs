//! Host-owned registry for opaque per-call [`CallLease`] tokens.
//!
//! Leases bind an extension callback back to an authoritative
//! `(extension_id, generation, session_id, invocation_id, operation_id, scope)`
//! tuple, optional monotonic expiry deadline, and cancellation token.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use loom_core::CancellationToken;
use loom_ext::abi::{CallLease, CallLeaseClaims, ServiceError};
use ring::rand::{SecureRandom, SystemRandom};

const LEASE_TOKEN_BYTES: usize = 16;

struct LeaseEntry {
    claims: CallLeaseClaims,
    deadline: Option<Instant>,
    cancel: CancellationToken,
}

/// Thread-safe registry minting, validating, and revoking [`CallLease`] tokens.
pub struct CallLeaseRegistry {
    rng: SystemRandom,
    entries: RwLock<HashMap<String, LeaseEntry>>,
}

impl Default for CallLeaseRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl CallLeaseRegistry {
    pub fn new() -> Self {
        Self {
            rng: SystemRandom::new(),
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Mints a fresh 128-bit random hex [`CallLease`] bound to `claims`,
    /// an optional monotonic `deadline`, and `cancel`.
    pub fn mint(
        &self,
        claims: CallLeaseClaims,
        deadline: Option<Instant>,
        cancel: CancellationToken,
    ) -> CallLease {
        let mut raw = [0u8; LEASE_TOKEN_BYTES];
        self.rng
            .fill(&mut raw)
            .expect("OS random source failed while minting call lease");
        let token = hex_encode(&raw);
        self.entries
            .write()
            .expect("call lease registry lock poisoned")
            .insert(
                token.clone(),
                LeaseEntry {
                    claims,
                    deadline,
                    cancel,
                },
            );
        CallLease::new(token)
    }

    /// Mints a [`CallLease`] wrapped in an RAII guard that revokes on drop.
    pub fn mint_guarded(
        self: &Arc<Self>,
        claims: CallLeaseClaims,
        deadline: Option<Instant>,
        cancel: CancellationToken,
    ) -> CallLeaseGuard {
        let lease = self.mint(claims, deadline, cancel);
        CallLeaseGuard {
            registry: Arc::clone(self),
            lease: Some(lease),
        }
    }

    /// Validates `lease` against `(expected_extension_id, expected_generation)`,
    /// expiry deadline, and cancellation state. Fails closed on any mismatch.
    pub fn validate(
        &self,
        lease: &CallLease,
        expected_extension_id: &str,
        expected_generation: u64,
    ) -> Result<CallLeaseClaims, ServiceError> {
        let entry = self
            .entries
            .read()
            .expect("call lease registry lock poisoned");
        let Some(entry) = entry.get(lease.as_str()) else {
            return Err(ServiceError::LeaseInvalid {
                reason: "unknown or revoked call lease".to_string(),
            });
        };
        if entry.claims.extension_id != expected_extension_id {
            return Err(ServiceError::LeaseInvalid {
                reason: "call lease extension mismatch".to_string(),
            });
        }
        if entry.claims.generation != expected_generation {
            return Err(ServiceError::LeaseInvalid {
                reason: "call lease generation mismatch".to_string(),
            });
        }
        if entry.cancel.is_cancelled() {
            return Err(ServiceError::LeaseInvalid {
                reason: "call lease cancelled".to_string(),
            });
        }
        if let Some(deadline) = entry.deadline
            && Instant::now() >= deadline
        {
            return Err(ServiceError::LeaseInvalid {
                reason: "call lease expired".to_string(),
            });
        }
        Ok(entry.claims.clone())
    }

    /// Revokes a single lease token. Returns `true` if it existed.
    pub fn revoke(&self, lease: &CallLease) -> bool {
        self.entries
            .write()
            .expect("call lease registry lock poisoned")
            .remove(lease.as_str())
            .is_some()
    }

    /// Revokes every lease minted for `generation`. Returns the number removed.
    pub fn revoke_generation(&self, generation: u64) -> usize {
        let mut entries = self
            .entries
            .write()
            .expect("call lease registry lock poisoned");
        let before = entries.len();
        entries.retain(|_, entry| entry.claims.generation != generation);
        before - entries.len()
    }

    pub fn len(&self) -> usize {
        self.entries
            .read()
            .expect("call lease registry lock poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// RAII handle that revokes its [`CallLease`] when dropped.
pub struct CallLeaseGuard {
    registry: Arc<CallLeaseRegistry>,
    lease: Option<CallLease>,
}

impl CallLeaseGuard {
    pub fn lease(&self) -> &CallLease {
        self.lease
            .as_ref()
            .expect("call lease guard already consumed")
    }

    /// Disarms automatic revocation and returns the inner [`CallLease`].
    pub fn into_lease(mut self) -> CallLease {
        self.lease
            .take()
            .expect("call lease guard already consumed")
    }
}

impl Drop for CallLeaseGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            self.registry.revoke(&lease);
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
