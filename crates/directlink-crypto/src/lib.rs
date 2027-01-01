//! DirectLink identity, TOFU PeerBook, 6-word SAS, Guest Invite Tokens, and mutual TLS 1.3.

pub mod error;
pub mod guest_token;
pub mod identity;
pub mod pairing;
pub mod peer_book;
pub mod sas;
pub mod tls;

pub use error::CryptoError;
pub use guest_token::{GuestInviteToken, GuestTokenPayload, GuestTokenReplayGuard};
pub use identity::{DeviceIdentity, PeerId};
pub use pairing::{PairingExchange, PairingKeys};
pub use peer_book::{PeerBook, PeerRecord, TrustPolicy};
pub use sas::{derive_sas_words, SAS_EXPORTER_LABEL, SAS_WORDLIST};
pub use tls::{
    build_client_config, build_server_config, extract_and_verify_ed25519_cert,
    generate_self_signed_cert, DirectLinkClientCertVerifier, DirectLinkServerCertVerifier,
    DIRECTLINK_ALPN,
};

/// Write a file that only the current user may read, because it holds secrets. On Windows, the
/// user's profile folder already sees to that.
fn write_private(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        // `mode` has no effect on a file left over from before.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(content)
    }
    #[cfg(not(unix))]
    std::fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_proto::Capabilities;
    use rustls::pki_types::ServerName;
    use rustls::{ClientConnection, ServerConnection};
    use std::sync::{Arc, RwLock};

    fn run_handshake(
        client_cfg: Arc<rustls::ClientConfig>,
        server_cfg: Arc<rustls::ServerConfig>,
    ) -> Result<(ClientConnection, ServerConnection), rustls::Error> {
        let server_name = ServerName::try_from("directlink.local").expect("valid server name");
        let mut client = ClientConnection::new(client_cfg, server_name)?;
        let mut server = ServerConnection::new(server_cfg)?;
        let mut c2s = Vec::new();
        let mut s2c = Vec::new();

        for _ in 0..16 {
            if client.wants_write() {
                c2s.clear();
                let _ = client.write_tls(&mut c2s);
                if !c2s.is_empty() {
                    let mut slice = c2s.as_slice();
                    let _ = server.read_tls(&mut slice);
                    server.process_new_packets()?;
                }
            }
            if server.wants_write() {
                s2c.clear();
                let _ = server.write_tls(&mut s2c);
                if !s2c.is_empty() {
                    let mut slice = s2c.as_slice();
                    let _ = client.read_tls(&mut slice);
                    client.process_new_packets()?;
                }
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok((client, server));
            }
        }
        Err(rustls::Error::General("handshake did not complete".into()))
    }

    #[test]
    fn mutual_tls13_handshake_and_sas_match_without_mitm() {
        let alice = DeviceIdentity::generate();
        let bob = DeviceIdentity::generate();

        let alice_book = Arc::new(RwLock::new(PeerBook::new()));
        let bob_book = Arc::new(RwLock::new(PeerBook::new()));

        let client_cfg = Arc::new(
            build_client_config(&alice, alice_book, TrustPolicy::Pinned(bob.peer_id()))
                .expect("client cfg"),
        );
        let server_cfg = Arc::new(
            build_server_config(&bob, bob_book, TrustPolicy::Pinned(alice.peer_id()))
                .expect("server cfg"),
        );

        let (client, server) = run_handshake(client_cfg, server_cfg).expect("handshake succeeds");
        assert_eq!(client.alpn_protocol(), Some(DIRECTLINK_ALPN));
        assert_eq!(server.alpn_protocol(), Some(DIRECTLINK_ALPN));

        let mut c_exp = [0u8; 32];
        let mut s_exp = [0u8; 32];
        client
            .export_keying_material(&mut c_exp, SAS_EXPORTER_LABEL, None)
            .expect("client exporter");
        server
            .export_keying_material(&mut s_exp, SAS_EXPORTER_LABEL, None)
            .expect("server exporter");
        assert_eq!(c_exp, s_exp);

        let alice_sas =
            derive_sas_words(&c_exp, &alice.public_key_bytes(), &bob.public_key_bytes())
                .expect("alice sas");
        let bob_sas = derive_sas_words(&s_exp, &bob.public_key_bytes(), &alice.public_key_bytes())
            .expect("bob sas");
        assert_eq!(alice_sas, bob_sas);
    }

    #[test]
    fn pinned_policy_rejects_mitm_and_sas_detects_active_proxy() {
        let alice = DeviceIdentity::generate();
        let bob = DeviceIdentity::generate();
        let mallory = DeviceIdentity::generate();

        // Alice pins Bob, but Mallory presents Mallory's cert -> rejected!
        let alice_book = Arc::new(RwLock::new(PeerBook::new()));
        let mallory_book = Arc::new(RwLock::new(PeerBook::new()));

        let client_cfg = Arc::new(
            build_client_config(&alice, Arc::clone(&alice_book), TrustPolicy::Pinned(bob.peer_id()))
                .expect("client cfg"),
        );
        let mallory_srv_cfg = Arc::new(
            build_server_config(&mallory, Arc::clone(&mallory_book), TrustPolicy::PeerBookOrTofu)
                .expect("mallory srv"),
        );
        assert!(run_handshake(client_cfg, mallory_srv_cfg).is_err());

        // Even under blind TOFU (Alice<->Mallory and Mallory<->Bob), 6-word SAS mismatches!
        let c1_cfg = Arc::new(
            build_client_config(&alice, alice_book, TrustPolicy::PeerBookOrTofu).expect("c1"),
        );
        let m1_cfg = Arc::new(
            build_server_config(&mallory, Arc::clone(&mallory_book), TrustPolicy::PeerBookOrTofu)
                .expect("m1"),
        );
        let (c1, _m1) = run_handshake(c1_cfg, m1_cfg).expect("alice-mallory tofu");

        let m2_cfg = Arc::new(
            build_client_config(&mallory, mallory_book, TrustPolicy::PeerBookOrTofu).expect("m2"),
        );
        let b2_cfg = Arc::new(
            build_server_config(
                &bob,
                Arc::new(RwLock::new(PeerBook::new())),
                TrustPolicy::PeerBookOrTofu,
            )
            .expect("b2"),
        );
        let (_m2, b2) = run_handshake(m2_cfg, b2_cfg).expect("mallory-bob tofu");

        let mut alice_exp = [0u8; 32];
        let mut bob_exp = [0u8; 32];
        c1.export_keying_material(&mut alice_exp, SAS_EXPORTER_LABEL, None)
            .expect("alice exp");
        b2.export_keying_material(&mut bob_exp, SAS_EXPORTER_LABEL, None)
            .expect("bob exp");

        let alice_sas =
            derive_sas_words(&alice_exp, &alice.public_key_bytes(), &mallory.public_key_bytes())
                .expect("alice sas");
        let bob_sas =
            derive_sas_words(&bob_exp, &bob.public_key_bytes(), &mallory.public_key_bytes())
                .expect("bob sas");
        assert_ne!(alice_sas, bob_sas);
    }

    #[test]
    fn guest_token_lifecycle_expiry_tamper_and_replay() {
        let host = DeviceIdentity::generate();
        let other = DeviceIdentity::generate();
        let now = 1_800_000_000;

        let token = GuestInviteToken::issue(&host, Capabilities::GUEST_COOP_DEFAULT, now, 600, true)
            .expect("issue token");

        // Valid right now
        assert!(token.verify(&host.verifying_key(), now + 100).is_ok());

        // Wrong host key rejected
        assert!(matches!(
            token.verify(&other.verifying_key(), now + 10),
            Err(CryptoError::GuestTokenHostMismatch)
        ));

        // Expired token rejected
        assert!(matches!(
            token.verify(&host.verifying_key(), now + 601),
            Err(CryptoError::GuestTokenExpired { .. })
        ));

        // Before issued_at rejected
        assert!(matches!(
            token.verify(&host.verifying_key(), now - 1),
            Err(CryptoError::GuestTokenNotYetValid { .. })
        ));

        // Tampered capability bit rejected
        let mut tampered = token.clone();
        tampered.payload.allowed_capabilities = Capabilities::TRUSTED_FULL;
        assert!(matches!(
            tampered.verify(&host.verifying_key(), now + 10),
            Err(CryptoError::InvalidSignature)
        ));

        // Single-use replay rejected
        let mut guard = GuestTokenReplayGuard::new();
        assert!(guard
            .verify_and_consume(&token, &host.verifying_key(), now + 10)
            .is_ok());
        assert!(matches!(
            guard.verify_and_consume(&token, &host.verifying_key(), now + 11),
            Err(CryptoError::GuestTokenReplayed)
        ));
    }

    #[test]
    fn peer_id_round_trip_and_trusted_only_policy() {
        let id = DeviceIdentity::generate();
        let encoded = id.peer_id().to_string();
        let parsed: PeerId = encoded.parse().expect("parse peer id");
        assert_eq!(parsed, id.peer_id());

        let mut book = PeerBook::new();
        assert!(matches!(
            book.verify_peer_key(&id.public_key_bytes(), TrustPolicy::TrustedOnly),
            Err(CryptoError::UntrustedPeer { .. })
        ));
        book.upsert(PeerRecord {
            peer_id: *id.peer_id().as_bytes(),
            public_key: id.public_key_bytes(),
            label: "Desktop".into(),
            trusted: true,
            unattended_allowed: true,
            outbound: false,
            shared_rendezvous_secret: Some([0x77; 32]),
            last_seen_unix: 1_900_000_000,
            default_capabilities: Capabilities::TRUSTED_FULL,
            last_mac: None,
            last_endpoints: vec![],
        });
        assert!(book.is_unattended_authorized(id.peer_id()));
        assert_eq!(
            book.verify_peer_key(&id.public_key_bytes(), TrustPolicy::TrustedOnly)
                .expect("trusted"),
            id.peer_id()
        );

        let path = std::env::temp_dir().join("dl_peerbook_roundtrip_test.json");
        book.save_to_file(&path).expect("save peerbook");
        let loaded = PeerBook::load_from_file(&path).expect("load peerbook");
        assert!(loaded.is_unattended_authorized(id.peer_id()));
        assert_eq!(
            loaded.get(id.peer_id()).expect("rec").shared_rendezvous_secret,
            Some([0x77; 32])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn files_with_secrets_are_readable_by_the_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("directlink_private_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let (id, book) = (dir.join("identity.dlid"), dir.join("peerbook.json"));
        DeviceIdentity::load_or_generate(&id).expect("identity");
        PeerBook::new().save_to_file(&book).expect("book");
        for path in [&id, &book] {
            let mode = std::fs::metadata(path).expect("saved").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
