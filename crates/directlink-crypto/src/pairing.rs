//! PIN pairing over SPAKE2.
//!
//! A six-digit PIN has about 20 bits of entropy, so any hash or MAC of it that an attacker can see
//! gives the PIN away after at most a million offline guesses. SPAKE2 never exposes such a value:
//! each run lets an attacker test exactly one guess, online, and the host counts wrong guesses.
//!
//! Both TLS identity keys are bound into the exchange, so relaying messages between two separate
//! TLS sessions yields different keys on each side and the confirmation fails.

use directlink_proto::normalize_pairing_pin;
use spake2::{Ed25519Group, Identity, Password, Spake2};

use crate::error::CryptoError;

/// One side of an in-progress pairing. Single use.
pub struct PairingExchange {
    state: Spake2<Ed25519Group>,
}

/// Keys both sides hold after an exchange. They match only when both used the same PIN.
pub struct PairingKeys {
    client_confirm: blake3::Hash,
    host_confirm: blake3::Hash,
    /// Long-term secret stored with the peer record.
    pub rendezvous_secret: [u8; 32],
}

impl PairingExchange {
    /// Start as the client. Returns the message to send to the host.
    pub fn client(pin: &str, client_key: &[u8; 32], host_key: &[u8; 32]) -> (Self, Vec<u8>) {
        let (state, msg) = Spake2::<Ed25519Group>::start_a(
            &Password::new(normalize_pairing_pin(pin).as_bytes()),
            &Identity::new(client_key),
            &Identity::new(host_key),
        );
        (Self { state }, msg)
    }

    /// Start as the host. Returns the message to send to the client.
    pub fn host(pin: &str, client_key: &[u8; 32], host_key: &[u8; 32]) -> (Self, Vec<u8>) {
        let (state, msg) = Spake2::<Ed25519Group>::start_b(
            &Password::new(normalize_pairing_pin(pin).as_bytes()),
            &Identity::new(client_key),
            &Identity::new(host_key),
        );
        (Self { state }, msg)
    }

    /// Combine with the other side's message. Succeeding does not mean the PINs matched: check the
    /// confirmation value from the other side.
    pub fn finish(self, peer_message: &[u8]) -> Result<PairingKeys, CryptoError> {
        let key = self
            .state
            .finish(peer_message)
            .map_err(|_| CryptoError::PairingMessage)?;
        let derive = |context: &str| blake3::derive_key(context, &key);
        Ok(PairingKeys {
            client_confirm: derive("directlink pairing v2 client confirmation").into(),
            host_confirm: derive("directlink pairing v2 host confirmation").into(),
            rendezvous_secret: derive("directlink pairing v2 rendezvous secret"),
        })
    }
}

impl PairingKeys {
    pub fn client_confirm(&self) -> [u8; 32] {
        *self.client_confirm.as_bytes()
    }

    pub fn host_confirm(&self) -> [u8; 32] {
        *self.host_confirm.as_bytes()
    }

    /// Constant-time check of the client's proof.
    pub fn verify_client(&self, confirm: &[u8; 32]) -> bool {
        self.client_confirm == *confirm
    }

    /// Constant-time check of the host's proof.
    pub fn verify_host(&self, confirm: &[u8; 32]) -> bool {
        self.host_confirm == *confirm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: [u8; 32] = [1; 32];
    const HOST: [u8; 32] = [2; 32];
    const MALLORY: [u8; 32] = [3; 32];

    fn run(client_pin: &str, host_pin: &str, host_seen_by_client: &[u8; 32]) -> (PairingKeys, PairingKeys) {
        let (c, c_msg) = PairingExchange::client(client_pin, &CLIENT, host_seen_by_client);
        let (h, h_msg) = PairingExchange::host(host_pin, &CLIENT, &HOST);
        (c.finish(&h_msg).expect("client"), h.finish(&c_msg).expect("host"))
    }

    #[test]
    fn same_pin_agrees_regardless_of_formatting() {
        let (c, h) = run("482-917", " 482 917", &HOST);
        assert!(h.verify_client(&c.client_confirm()));
        assert!(c.verify_host(&h.host_confirm()));
        assert_eq!(c.rendezvous_secret, h.rendezvous_secret);
        // The two proofs differ, so one side's cannot be echoed back as the other's.
        assert!(!c.verify_host(&c.client_confirm()));
    }

    #[test]
    fn wrong_pin_or_relayed_identity_fails() {
        let (c, h) = run("482917", "482918", &HOST);
        assert!(!h.verify_client(&c.client_confirm()));
        let (c, h) = run("482917", "482917", &MALLORY);
        assert!(!h.verify_client(&c.client_confirm()));
    }

    #[test]
    fn malformed_message_is_rejected() {
        let (c, _) = PairingExchange::client("1", &CLIENT, &HOST);
        assert!(c.finish(b"short").is_err());
    }
}
