use std::fmt;
use std::path::Path;
use std::str::FromStr;

use directlink_proto::crockford;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::rngs::OsRng;

use crate::error::CryptoError;

/// Standard RFC 8410 DER prefix for an Ed25519 PrivateKeyInfo (PKCS#8 v1) wrapping a 32-byte seed.
const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// Magic header for persisted identity seed files.
const IDENTITY_FILE_MAGIC: &[u8; 8] = b"DLIDv01\n";

/// Compact 128-bit cryptographic device identifier derived as `BLAKE3(pubkey)[0..16]`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerId(pub [u8; 16]);

impl PeerId {
    /// Derive a `PeerId` from a raw 32-byte Ed25519 public key.
    pub fn from_public_key(public_key: &[u8; 32]) -> Self {
        let hash = blake3::hash(public_key);
        let mut id = [0u8; 16];
        id.copy_from_slice(&hash.as_bytes()[..16]);
        Self(id)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Format as Crockford Base32 string.
    pub fn to_base32(&self) -> String {
        crockford::encode(&self.0)
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_base32())
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerId({})", self.to_base32())
    }
}

impl FromStr for PeerId {
    type Err = CryptoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let decoded =
            crockford::decode(s.trim()).map_err(|e| CryptoError::InvalidPeerId(e.to_string()))?;
        if decoded.len() != 16 {
            return Err(CryptoError::InvalidPeerId(format!(
                "expected 16 bytes, got {}",
                decoded.len()
            )));
        }
        let mut id = [0u8; 16];
        id.copy_from_slice(&decoded);
        Ok(Self(id))
    }
}

/// Persistent Ed25519 device identity (never leaves the device).
#[derive(Clone)]
pub struct DeviceIdentity {
    signing_key: SigningKey,
    peer_id: PeerId,
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("peer_id", &self.peer_id)
            .finish_non_exhaustive()
    }
}

impl DeviceIdentity {
    /// Generate a fresh random Ed25519 identity using the OS CSPRNG.
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        let peer_id = PeerId::from_public_key(signing_key.verifying_key().as_bytes());
        Self {
            signing_key,
            peer_id,
        }
    }

    /// Reconstruct an identity deterministically from a 32-byte Ed25519 seed.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let signing_key = SigningKey::from_bytes(&seed);
        let peer_id = PeerId::from_public_key(signing_key.verifying_key().as_bytes());
        Self {
            signing_key,
            peer_id,
        }
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        *self.signing_key.verifying_key().as_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> Signature {
        self.signing_key.sign(message)
    }

    /// Export standard RFC 8410 48-byte PKCS#8 v1 DER for `rcgen` / `rustls`.
    pub fn to_pkcs8_der(&self) -> [u8; 48] {
        let mut der = [0u8; 48];
        der[..16].copy_from_slice(&ED25519_PKCS8_PREFIX);
        der[16..].copy_from_slice(&self.signing_key.to_bytes());
        der
    }

    /// Atomically save the identity key seed to disk (`temp` + `rename`).
    pub fn save_to_file(&self, path: &Path) -> Result<(), CryptoError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut content = Vec::with_capacity(IDENTITY_FILE_MAGIC.len() + 32);
        content.extend_from_slice(IDENTITY_FILE_MAGIC);
        content.extend_from_slice(&self.signing_key.to_bytes());

        let tmp_path = path.with_extension("dlid.tmp");
        crate::write_private(&tmp_path, &content)?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Load an existing identity from disk, or generate and persist a new one if absent.
    pub fn load_or_generate(path: &Path) -> Result<Self, CryptoError> {
        if !path.exists() {
            let id = Self::generate();
            id.save_to_file(path)?;
            return Ok(id);
        }
        let raw = std::fs::read(path)?;
        if raw.len() != IDENTITY_FILE_MAGIC.len() + 32 || !raw.starts_with(IDENTITY_FILE_MAGIC) {
            return Err(CryptoError::InvalidIdentityFormat);
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&raw[IDENTITY_FILE_MAGIC.len()..]);
        Ok(Self::from_seed(seed))
    }
}
