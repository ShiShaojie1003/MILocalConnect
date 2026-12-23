//! TLS configuration for `LocalSend`'s self-signed LAN transport.
//!
//! Peers use self-signed certificates, so the client verifier checks the
//! certificate DER against the fingerprint advertised by the peer (when one
//! is known) instead of a public CA chain. A first contact without a pinned
//! fingerprint records the presented certificate fingerprint so callers can
//! compare it with the identity returned by `/register`.

use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, ServerConfig, SignatureScheme,
};

use crate::identity::{Identity, sha256_hex};

#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Builds the server TLS configuration from the device identity.
pub fn server_config(identity: &Identity) -> Result<ServerConfig, String> {
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS 协议版本配置失败：{error}"))?
        .with_no_client_auth()
        .with_single_cert(identity.cert_chain(), identity.key_der()?)
        .map_err(|error| format!("TLS 服务端证书配置失败：{error}"))?;
    Ok(config)
}

/// Certificate fingerprint observed during a TLS handshake.
pub type CapturedFingerprint = Arc<Mutex<Option<String>>>;

#[derive(Debug)]
struct FingerprintVerifier {
    expected: Option<String>,
    captured: CapturedFingerprint,
    supported: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let fingerprint = sha256_hex(end_entity).to_ascii_uppercase();
        if let Some(expected) = &self.expected
            && !expected.eq_ignore_ascii_case(&fingerprint)
        {
            return Err(TlsError::General(
                "LocalSend 对端证书指纹与发现信息不一致".to_owned(),
            ));
        }
        if let Ok(mut slot) = self.captured.lock() {
            *slot = Some(fingerprint);
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Builds a client TLS configuration that pins `expected_fingerprint` when
/// present and stores the observed certificate fingerprint in `captured`.
pub fn client_config(
    identity: &Identity,
    expected_fingerprint: Option<&str>,
    captured: CapturedFingerprint,
) -> Result<ClientConfig, String> {
    let provider = provider();
    let supported = provider.signature_verification_algorithms;
    let verifier = Arc::new(FingerprintVerifier {
        expected: expected_fingerprint.map(|value| value.trim().to_ascii_uppercase()),
        captured,
        supported,
    });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS 协议版本配置失败：{error}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain(), identity.key_der()?)
        .map_err(|error| format!("TLS 客户端证书配置失败：{error}"))?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_and_client_configs_build() {
        let dir = std::env::temp_dir().join(format!(
            "mc-localsend-tls-{}",
            crate::protocol::random_token(4)
        ));
        let identity = crate::identity::load_or_create(&dir).expect("identity");
        let server = server_config(&identity);
        assert!(server.is_ok(), "{server:?}");
        let captured = Arc::new(Mutex::new(None));
        let client = client_config(&identity, Some(&identity.fingerprint), captured);
        assert!(client.is_ok(), "{client:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
