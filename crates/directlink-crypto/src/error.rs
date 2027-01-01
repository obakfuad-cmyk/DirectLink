use thiserror::Error;

use crate::identity::PeerId;

/// Errors produced by identity management, PeerBook verification, SAS, guest tokens, and TLS 1.3.
#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid PeerId encoding: {0}")]
    InvalidPeerId(String),

    #[error("invalid identity file format")]
    InvalidIdentityFormat,

    #[error("Ed25519 signature verification failed")]
    InvalidSignature,

    #[error("X.509 certificate parsing failed: {0}")]
    InvalidCertificate(String),

    #[error("certificate public key algorithm is not Ed25519 (OID 1.3.101.112)")]
    UnsupportedKeyAlgorithm,

    #[error("MITM key mismatch for PeerId {peer_id}: presented key differs from pinned/known key")]
    PeerKeyMismatch { peer_id: PeerId },

    #[error("unknown peer {peer_id} rejected by TrustedOnly policy")]
    UntrustedPeer { peer_id: PeerId },

    #[error("guest token expired (expires_at={expires_at}, now={now})")]
    GuestTokenExpired { expires_at: u64, now: u64 },

    #[error("guest token not yet valid (issued_at={issued_at}, now={now})")]
    GuestTokenNotYetValid { issued_at: u64, now: u64 },

    #[error("guest token host PeerId mismatch")]
    GuestTokenHostMismatch,

    #[error("guest token replay detected (single-use token already consumed)")]
    GuestTokenReplayed,

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("pairing message was malformed")]
    PairingMessage,

    #[error("HKDF expansion failed")]
    HkdfError,

    #[error("certificate generation failed: {0}")]
    CertGen(String),

    #[error("TLS configuration error: {0}")]
    TlsConfig(String),
}
