//! TLS 1.3 with a certificate on both sides and no certificate authority.
//!
//! Each side accepts any well-formed certificate, but rustls still makes the peer sign the
//! handshake with that certificate's key. The certificate's hash is then the peer's
//! [`DeviceId`], and the caller decides what that ID is allowed to do. A client that knows which
//! device it expects (from discovery or the trusted list) pins the ID in the verifier, so the
//! handshake fails before anything is sent to an impostor.
//!
//! Session resumption is off: every connection does a full handshake, so every connection
//! proves both keys again.

use crate::identity::{DeviceId, Identity};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use std::sync::Arc;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn algorithms() -> WebPkiSupportedAlgorithms {
    rustls::crypto::ring::default_provider().signature_verification_algorithms
}

#[derive(Debug)]
struct PeerVerifier {
    algs: WebPkiSupportedAlgorithms,
    /// For a client: the server it means to reach. None accepts any ID (manual connections),
    /// and the caller reports the ID it got.
    expect: Option<DeviceId>,
}

impl PeerVerifier {
    fn check(&self, cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        match self.expect {
            Some(want) if DeviceId::of_certificate(cert) != want => Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure)),
            _ => Ok(()),
        }
    }

    fn tls13(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }
}

impl ServerCertVerifier for PeerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for PeerVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(&self, end_entity: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: UnixTime) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn key(identity: &Identity) -> PrivateKeyDer<'static> {
    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()))
}

pub fn server_config(identity: &Identity) -> Result<Arc<rustls::ServerConfig>, rustls::Error> {
    let verifier = Arc::new(PeerVerifier { algs: algorithms(), expect: None });
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![CertificateDer::from(identity.cert_der.clone())], key(identity))?;
    cfg.alpn_protocols = vec![crate::ALPN.to_vec()];
    cfg.send_tls13_tickets = 0;
    cfg.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    Ok(Arc::new(cfg))
}

pub fn client_config(identity: &Identity, expect: Option<DeviceId>) -> Result<Arc<rustls::ClientConfig>, rustls::Error> {
    let verifier = Arc::new(PeerVerifier { algs: algorithms(), expect });
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![CertificateDer::from(identity.cert_der.clone())], key(identity))?;
    cfg.alpn_protocols = vec![crate::ALPN.to_vec()];
    cfg.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(cfg))
}

/// The name a client puts in SNI. It is not checked: identity comes from the certificate pin.
pub fn server_name() -> ServerName<'static> {
    ServerName::try_from("zipp.invalid").expect("static name is valid")
}

/// The peer's ID after a completed handshake.
pub fn peer_id(conn: &rustls::CommonState) -> Option<DeviceId> {
    conn.peer_certificates().and_then(|c| c.first()).map(|c| DeviceId::of_certificate(c))
}

/// A 6-digit code both sides derive from the TLS session (RFC 8446 exporter). A
/// machine-in-the-middle ends up with two different sessions, so the users would see two
/// different codes. Comparing them is what makes marking a device as your own safe on an
/// untrusted network.
pub fn pairing_code<D>(conn: &rustls::ConnectionCommon<D>) -> Option<String> {
    let mut out = [0u8; 8];
    conn.export_keying_material(&mut out, b"EXPORTER-zipp-pairing", None).ok()?;
    let n = u64::from_be_bytes(out) % 1_000_000;
    Some(format!("{:03} {:03}", n / 1000, n % 1000))
}
