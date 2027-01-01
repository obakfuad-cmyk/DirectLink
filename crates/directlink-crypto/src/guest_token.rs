use std::collections::HashSet;

use directlink_proto::Capabilities;
use ed25519_dalek::{Signature, VerifyingKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::error::CryptoError;
use crate::identity::{DeviceIdentity, PeerId};

const TOKEN_DOMAIN_PREFIX: &[u8] = b"directlink-guest-token-v1:";

/// Signed payload inside a time-bounded Guest Invite Token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestTokenPayload {
    pub token_id: [u8; 16],
    pub host_peer_id: [u8; 16],
    pub allowed_capabilities: Capabilities,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub single_use: bool,
}

/// Host-signed Guest Invite Token for ephemeral co-op / support sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestInviteToken {
    pub payload: GuestTokenPayload,
    pub signature: Vec<u8>,
}

impl GuestInviteToken {
    /// Issue a new Guest Invite Token signed by the Host's Ed25519 identity.
    pub fn issue(
        host_identity: &DeviceIdentity,
        allowed_capabilities: Capabilities,
        now_unix: u64,
        ttl_seconds: u64,
        single_use: bool,
    ) -> Result<Self, CryptoError> {
        let mut token_id = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut token_id);
        let payload = GuestTokenPayload {
            token_id,
            host_peer_id: *host_identity.peer_id().as_bytes(),
            allowed_capabilities,
            issued_at_unix: now_unix,
            expires_at_unix: now_unix.saturating_add(ttl_seconds),
            single_use,
        };
        let msg = signing_bytes(&payload)?;
        let sig = host_identity.sign(&msg);
        Ok(Self {
            payload,
            signature: sig.to_bytes().to_vec(),
        })
    }

    /// Serialize token for transport inside `ConnectionTicket` or `ControlMessage::Hello`.
    pub fn to_bytes(&self) -> Result<Vec<u8>, CryptoError> {
        postcard::to_allocvec(self).map_err(|e| CryptoError::Serialization(e.to_string()))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        postcard::from_bytes(bytes).map_err(|e| CryptoError::Serialization(e.to_string()))
    }

    /// Verify Ed25519 signature (strict), host PeerId match, and validity time window.
    pub fn verify(&self, host_pubkey: &VerifyingKey, now_unix: u64) -> Result<(), CryptoError> {
        let expected_host_id = PeerId::from_public_key(host_pubkey.as_bytes());
        if self.payload.host_peer_id != *expected_host_id.as_bytes() {
            return Err(CryptoError::GuestTokenHostMismatch);
        }
        if now_unix < self.payload.issued_at_unix {
            return Err(CryptoError::GuestTokenNotYetValid {
                issued_at: self.payload.issued_at_unix,
                now: now_unix,
            });
        }
        if now_unix > self.payload.expires_at_unix {
            return Err(CryptoError::GuestTokenExpired {
                expires_at: self.payload.expires_at_unix,
                now: now_unix,
            });
        }
        let sig_bytes: [u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| CryptoError::InvalidSignature)?;
        let sig = Signature::from_bytes(&sig_bytes);
        let msg = signing_bytes(&self.payload)?;
        host_pubkey
            .verify_strict(&msg, &sig)
            .map_err(|_| CryptoError::InvalidSignature)
    }
}

fn signing_bytes(payload: &GuestTokenPayload) -> Result<Vec<u8>, CryptoError> {
    let encoded =
        postcard::to_allocvec(payload).map_err(|e| CryptoError::Serialization(e.to_string()))?;
    let mut msg = Vec::with_capacity(TOKEN_DOMAIN_PREFIX.len() + encoded.len());
    msg.extend_from_slice(TOKEN_DOMAIN_PREFIX);
    msg.extend_from_slice(&encoded);
    Ok(msg)
}

/// Replay guard tracking consumed single-use Guest Invite Token IDs.
#[derive(Debug, Default)]
pub struct GuestTokenReplayGuard {
    consumed: HashSet<[u8; 16]>,
}

impl GuestTokenReplayGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Verify and atomically mark a single-use token as consumed.
    pub fn verify_and_consume(
        &mut self,
        token: &GuestInviteToken,
        host_pubkey: &VerifyingKey,
        now_unix: u64,
    ) -> Result<(), CryptoError> {
        token.verify(host_pubkey, now_unix)?;
        if token.payload.single_use && !self.consumed.insert(token.payload.token_id) {
            return Err(CryptoError::GuestTokenReplayed);
        }
        Ok(())
    }
}
