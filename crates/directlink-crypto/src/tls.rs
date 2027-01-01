use std::sync::{Arc, RwLock};

use ed25519_dalek::{Signature, VerifyingKey};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ED25519};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName as RustlsDn, Error as TlsError,
    ServerConfig, SignatureScheme,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::error::CryptoError;
use crate::identity::{DeviceIdentity, PeerId};
use crate::peer_book::{PeerBook, TrustPolicy};

/// ALPN protocol identifier for DirectLink QUIC sessions.
pub const DIRECTLINK_ALPN: &[u8] = b"directlink/1";

/// RFC 8410 Ed25519 OID (`1.3.101.112`).
const ED25519_OID_STR: &str = "1.3.101.112";

/// Generate a self-signed Ed25519 X.509 certificate and PKCS#8 private key for mutual TLS 1.3.
pub fn generate_self_signed_cert(
    identity: &DeviceIdentity,
) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), CryptoError> {
    let pkcs8 = identity.to_pkcs8_der();
    let key_pair = KeyPair::from_pkcs8_der_and_sign_algo(&pkcs8.as_slice().into(), &PKCS_ED25519)
        .map_err(|e| CryptoError::CertGen(e.to_string()))?;

    let mut params = CertificateParams::new(vec!["directlink.local".to_owned()])
        .map_err(|e| CryptoError::CertGen(e.to_string()))?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, identity.peer_id().to_base32());
    params.distinguished_name = dn;

    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| CryptoError::CertGen(e.to_string()))?;

    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.to_vec()));
    Ok((cert_der, key_der))
}

/// Parse an X.509 certificate, assert Ed25519 key type, verify its strict self-signature,
/// and return `(raw_ed25519_pubkey, PeerId)`.
pub fn extract_and_verify_ed25519_cert(
    cert_der: &CertificateDer<'_>,
) -> Result<([u8; 32], PeerId), CryptoError> {
    let (rem, cert) = X509Certificate::from_der(cert_der.as_ref())
        .map_err(|e| CryptoError::InvalidCertificate(e.to_string()))?;
    if !rem.is_empty() {
        return Err(CryptoError::InvalidCertificate(
            "trailing bytes after X.509 certificate".to_owned(),
        ));
    }

    let spki = cert.public_key();
    if spki.algorithm.algorithm.to_id_string() != ED25519_OID_STR {
        return Err(CryptoError::UnsupportedKeyAlgorithm);
    }
    if cert.signature_algorithm.algorithm.to_id_string() != ED25519_OID_STR {
        return Err(CryptoError::UnsupportedKeyAlgorithm);
    }

    let pubkey_bytes: [u8; 32] = spki
        .subject_public_key
        .data
        .as_ref()
        .try_into()
        .map_err(|_| CryptoError::InvalidCertificate("invalid Ed25519 key length".to_owned()))?;
    let verifying_key = VerifyingKey::from_bytes(&pubkey_bytes)
        .map_err(|e| CryptoError::InvalidCertificate(e.to_string()))?;

    let sig_bytes: [u8; 64] = cert
        .signature_value
        .data
        .as_ref()
        .try_into()
        .map_err(|_| CryptoError::InvalidCertificate("invalid Ed25519 sig length".to_owned()))?;
    let signature = Signature::from_bytes(&sig_bytes);

    verifying_key
        .verify_strict(cert.tbs_certificate.as_ref(), &signature)
        .map_err(|_| CryptoError::InvalidSignature)?;

    let peer_id = PeerId::from_public_key(&pubkey_bytes);
    Ok((pubkey_bytes, peer_id))
}

fn verify_against_peer_book(
    end_entity: &CertificateDer<'_>,
    peer_book: &RwLock<PeerBook>,
    policy: TrustPolicy,
) -> Result<(), TlsError> {
    let (pubkey, _peer_id) = extract_and_verify_ed25519_cert(end_entity)
        .map_err(|e| TlsError::General(e.to_string()))?;
    let book = peer_book
        .read()
        .map_err(|_| TlsError::General("peer book lock poisoned".to_owned()))?;
    book.verify_peer_key(&pubkey, policy)
        .map_err(|e| TlsError::General(e.to_string()))?;
    Ok(())
}

/// Ring crypto provider wrapper (`ring` is selected on Windows to avoid NASM/CMake builds).
#[allow(deprecated)]
fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Custom TLS 1.3 server certificate verifier backed by the local `PeerBook`.
#[derive(Debug)]
pub struct DirectLinkServerCertVerifier {
    peer_book: Arc<RwLock<PeerBook>>,
    policy: TrustPolicy,
    provider: Arc<CryptoProvider>,
}

impl DirectLinkServerCertVerifier {
    pub fn new(peer_book: Arc<RwLock<PeerBook>>, policy: TrustPolicy) -> Self {
        Self {
            peer_book,
            policy,
            provider: ring_provider(),
        }
    }
}

impl ServerCertVerifier for DirectLinkServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        verify_against_peer_book(end_entity, &self.peer_book, self.policy)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Custom mutual-TLS 1.3 client certificate verifier backed by the local `PeerBook`.
#[derive(Debug)]
pub struct DirectLinkClientCertVerifier {
    peer_book: Arc<RwLock<PeerBook>>,
    policy: TrustPolicy,
    provider: Arc<CryptoProvider>,
}

impl DirectLinkClientCertVerifier {
    pub fn new(peer_book: Arc<RwLock<PeerBook>>, policy: TrustPolicy) -> Self {
        Self {
            peer_book,
            policy,
            provider: ring_provider(),
        }
    }
}

impl ClientCertVerifier for DirectLinkClientCertVerifier {
    fn root_hint_subjects(&self) -> &[RustlsDn] {
        &[]
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        verify_against_peer_book(end_entity, &self.peer_book, self.policy)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build a TLS 1.3-only mutual-auth `ServerConfig` using the `ring` crypto backend.
pub fn build_server_config(
    identity: &DeviceIdentity,
    peer_book: Arc<RwLock<PeerBook>>,
    policy: TrustPolicy,
) -> Result<ServerConfig, CryptoError> {
    let (cert, key) = generate_self_signed_cert(identity)?;
    let verifier = Arc::new(DirectLinkClientCertVerifier::new(peer_book, policy));
    let provider = ring_provider();
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| CryptoError::TlsConfig(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert], key)
        .map_err(|e| CryptoError::TlsConfig(e.to_string()))?;
    cfg.alpn_protocols = vec![DIRECTLINK_ALPN.to_vec()];
    Ok(cfg)
}

/// Build a TLS 1.3-only mutual-auth `ClientConfig` using the `ring` crypto backend.
pub fn build_client_config(
    identity: &DeviceIdentity,
    peer_book: Arc<RwLock<PeerBook>>,
    policy: TrustPolicy,
) -> Result<ClientConfig, CryptoError> {
    let (cert, key) = generate_self_signed_cert(identity)?;
    let verifier = Arc::new(DirectLinkServerCertVerifier::new(peer_book, policy));
    let provider = ring_provider();
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| CryptoError::TlsConfig(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![cert], key)
        .map_err(|e| CryptoError::TlsConfig(e.to_string()))?;
    cfg.alpn_protocols = vec![DIRECTLINK_ALPN.to_vec()];
    Ok(cfg)
}
