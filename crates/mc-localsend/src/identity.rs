//! Self-signed device identity for `LocalSend`.
//!
//! The `LocalSend` fingerprint is the uppercase hex SHA-256 of the certificate
//! DER. The certificate and private key are persisted under the app data
//! directory so the fingerprint stays stable across restarts.

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::protocol::hex_encode;

/// Device certificate, private key and derived fingerprint.
#[derive(Clone, Debug)]
pub struct Identity {
    /// PEM-encoded private key.
    pub key_pem: String,
    /// PEM-encoded self-signed certificate.
    pub cert_pem: String,
    /// DER bytes of the leaf certificate.
    pub cert_der: Vec<u8>,
    /// Uppercase SHA-256 fingerprint of `cert_der`.
    pub fingerprint: String,
}

/// SHA-256 digest of `data` as lowercase hex.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_encode(&hasher.finalize())
}

impl Identity {
    /// Parses the private key for rustls.
    pub fn key_der(&self) -> Result<rustls_pki_types::PrivateKeyDer<'static>, String> {
        let mut cursor = std::io::Cursor::new(self.key_pem.as_bytes());
        rustls_pemfile::private_key(&mut cursor)
            .map_err(|error| format!("无法解析私钥：{error}"))?
            .ok_or_else(|| "私钥文件不包含有效的 PEM 块".to_owned())
    }

    /// Certificate chain presented to peers.
    #[must_use]
    pub fn cert_chain(&self) -> Vec<rustls_pki_types::CertificateDer<'static>> {
        vec![rustls_pki_types::CertificateDer::from(
            self.cert_der.clone(),
        )]
    }
}

/// Loads an existing identity from `dir` or creates a fresh one.
pub fn load_or_create(dir: &Path) -> Result<Identity, String> {
    let key_path = dir.join("key.pem");
    let cert_path = dir.join("cert.pem");
    if key_path.exists() && cert_path.exists() {
        let key_pem =
            std::fs::read_to_string(&key_path).map_err(|error| format!("无法读取私钥：{error}"))?;
        let cert_pem = std::fs::read_to_string(&cert_path)
            .map_err(|error| format!("无法读取证书：{error}"))?;
        match identity_from_pem(key_pem.clone(), cert_pem.clone()) {
            Ok(identity) => return Ok(identity),
            Err(error) => {
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_millis());
                let _ = std::fs::copy(&key_path, dir.join(format!("key.pem.invalid-{stamp}")));
                let _ = std::fs::copy(&cert_path, dir.join(format!("cert.pem.invalid-{stamp}")));
                let _ = error;
            }
        }
    }
    generate(dir)
}

fn identity_from_pem(key_pem: String, cert_pem: String) -> Result<Identity, String> {
    let mut cursor = std::io::Cursor::new(cert_pem.as_bytes());
    let certs: Vec<_> = rustls_pemfile::certs(&mut cursor)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("证书 PEM 解析失败：{error}"))?;
    let cert = certs.first().ok_or_else(|| "证书文件为空".to_owned())?;
    let cert_der = cert.to_vec();
    let mut key_cursor = std::io::Cursor::new(key_pem.as_bytes());
    let key = rustls_pemfile::private_key(&mut key_cursor)
        .map_err(|error| format!("私钥 PEM 解析失败：{error}"))?
        .ok_or_else(|| "私钥文件为空".to_owned())?;
    drop(key);
    let fingerprint = sha256_hex(&cert_der).to_ascii_uppercase();
    Ok(Identity {
        key_pem,
        cert_pem,
        cert_der,
        fingerprint,
    })
}

fn generate(dir: &Path) -> Result<Identity, String> {
    use rcgen::{
        CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    };

    std::fs::create_dir_all(dir).map_err(|error| format!("无法创建证书目录：{error}"))?;

    let mut sans = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];
    for ip in crate::netinfo::local_ipv4_interfaces() {
        if !sans.contains(&ip) {
            sans.push(ip);
        }
    }

    let key_pair = KeyPair::generate().map_err(|error| format!("生成密钥失败：{error}"))?;
    let mut params =
        CertificateParams::new(sans).map_err(|error| format!("证书参数无效：{error}"))?;
    params
        .distinguished_name
        .push(DnType::CommonName, "MILocalConnect");
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let cert = params
        .self_signed(&key_pair)
        .map_err(|error| format!("签发证书失败：{error}"))?;
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();

    std::fs::write(dir.join("key.pem"), &key_pem)
        .map_err(|error| format!("写入私钥失败：{error}"))?;
    std::fs::write(dir.join("cert.pem"), &cert_pem)
        .map_err(|error| format!("写入证书失败：{error}"))?;

    identity_from_pem(key_pem, cert_pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_reloads_identity_with_same_fingerprint() {
        let dir = std::env::temp_dir().join(format!(
            "mc-localsend-id-{}",
            crate::protocol::random_token(5)
        ));
        let id1 = load_or_create(&dir).expect("create identity");
        assert_eq!(id1.fingerprint.len(), 64);
        assert!(id1.cert_pem.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(id1.key_pem.contains("PRIVATE KEY"));
        assert_eq!(
            sha256_hex(&id1.cert_der).to_ascii_uppercase(),
            id1.fingerprint
        );
        assert_eq!(id1.fingerprint, id1.fingerprint.to_ascii_uppercase());

        let id2 = load_or_create(&dir).expect("reload identity");
        assert_eq!(id1.fingerprint, id2.fingerprint);
        assert_eq!(id1.cert_der, id2.cert_der);
        assert_eq!(id1.key_pem, id2.key_pem);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_files_are_backed_up_and_regenerated() {
        let dir = std::env::temp_dir().join(format!(
            "mc-localsend-bad-{}",
            crate::protocol::random_token(5)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("key.pem"), "garbage").unwrap();
        std::fs::write(dir.join("cert.pem"), "garbage").unwrap();
        let id = load_or_create(&dir).expect("regenerated");
        assert_eq!(id.fingerprint.len(), 64);
        let backups = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".invalid-"))
            .count();
        assert_eq!(backups, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
