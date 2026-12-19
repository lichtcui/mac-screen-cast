use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
    ServerName, UnixTime,
};
use rustls::{DigitallySignedStruct, SignatureScheme};

pub type TlsConfig = Arc<rustls::ServerConfig>;

/// Errors from loading or configuring TLS material.
#[derive(Debug)]
pub enum TlsError {
    ReadCert { path: String, source: String },
    ReadKey { path: String, source: String },
    InvalidCert { path: String, reason: String },
    InvalidKey { path: String, reason: String },
    Protocol(String),
    KeyMismatch(String),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsError::ReadCert { path, source } => {
                write!(f, "Cannot read TLS certificate {path}: {source}")
            }
            TlsError::ReadKey { path, source } => {
                write!(f, "Cannot read TLS key {path}: {source}")
            }
            TlsError::InvalidCert { path, reason } => {
                write!(f, "Invalid TLS certificate {path}: {reason}")
            }
            TlsError::InvalidKey { path, reason } => {
                write!(f, "Invalid TLS key {path}: {reason}")
            }
            TlsError::Protocol(e) => write!(f, "TLS protocol configuration failed: {e}"),
            TlsError::KeyMismatch(e) => write!(f, "TLS certificate/key mismatch: {e}"),
        }
    }
}

impl std::error::Error for TlsError {}

fn decode_pem_blocks(pem: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut blocks = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in pem.lines() {
        let line = line.trim();
        if let Some(label) = line
            .strip_prefix("-----BEGIN ")
            .and_then(|s| s.strip_suffix("-----"))
        {
            if current.is_some() {
                return Err("nested PEM block".into());
            }
            current = Some((label.to_string(), String::new()));
        } else if let Some(label) = line
            .strip_prefix("-----END ")
            .and_then(|s| s.strip_suffix("-----"))
        {
            let Some((start_label, data)) = current.take() else {
                return Err("PEM END without BEGIN".into());
            };
            if start_label != label {
                return Err(format!(
                    "PEM label mismatch: BEGIN {} / END {}",
                    start_label, label
                ));
            }
            let cleaned: String = data.chars().filter(|c| !c.is_whitespace()).collect();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(cleaned.as_bytes())
                .map_err(|e| format!("invalid base64 in PEM {} block: {}", label, e))?;
            blocks.push((label.to_string(), bytes));
        } else if let Some((_, data)) = current.as_mut() {
            data.push_str(line);
        }
    }
    if current.is_some() {
        return Err("unterminated PEM block".into());
    }
    Ok(blocks)
}

fn parse_certificates(pem: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs: Vec<CertificateDer<'static>> = decode_pem_blocks(pem)?
        .into_iter()
        .filter(|(label, _)| label == "CERTIFICATE")
        .map(|(_, der)| CertificateDer::from(der))
        .collect();
    if certs.is_empty() {
        return Err("no CERTIFICATE block found in TLS certificate file".into());
    }
    Ok(certs)
}

fn parse_private_key(pem: &str) -> Result<PrivateKeyDer<'static>, String> {
    let blocks = decode_pem_blocks(pem)?;
    for (label, der) in blocks {
        let key = match label.as_str() {
            "PRIVATE KEY" => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der)),
            "RSA PRIVATE KEY" => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der)),
            "EC PRIVATE KEY" => PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der)),
            _ => continue,
        };
        return Ok(key);
    }
    Err("no supported private key block in TLS key file (expected PRIVATE KEY, RSA PRIVATE KEY, or EC PRIVATE KEY)".into())
}

/// Load a PEM certificate chain and private key and build a rustls server config
/// shared by the HTTPS and WSS listeners.
#[allow(deprecated)] // ring backend is intentional; keep it until migrating crypto providers
pub fn load_server_config(cert_path: &Path, key_path: &Path) -> Result<TlsConfig, TlsError> {
    let cert_pem = fs::read_to_string(cert_path).map_err(|e| TlsError::ReadCert {
        path: cert_path.display().to_string(),
        source: e.to_string(),
    })?;
    let key_pem = fs::read_to_string(key_path).map_err(|e| TlsError::ReadKey {
        path: key_path.display().to_string(),
        source: e.to_string(),
    })?;
    let certs = parse_certificates(&cert_pem).map_err(|reason| TlsError::InvalidCert {
        path: cert_path.display().to_string(),
        reason,
    })?;
    let key = parse_private_key(&key_pem).map_err(|reason| TlsError::InvalidKey {
        path: key_path.display().to_string(),
        reason,
    })?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError::Protocol(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| TlsError::KeyMismatch(e.to_string()))?;
    Ok(Arc::new(config))
}

/// Client config that accepts any certificate, used only for the parent
/// process' loopback `/ready` probe against a child with a local self-signed cert.
#[allow(deprecated)] // ring backend is intentional; keep it until migrating crypto providers
pub fn insecure_client_config() -> Result<Arc<rustls::ClientConfig>, TlsError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError::Protocol(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert { provider }))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[derive(Debug)]
struct AcceptAnyServerCert {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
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
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_block_decodes_payload() {
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        let blocks = decode_pem_blocks(pem).unwrap();
        assert_eq!(blocks, vec![("CERTIFICATE".into(), vec![1, 2, 3])]);
    }

    #[test]
    fn pem_block_rejects_mismatched_end_label() {
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END PRIVATE KEY-----\n";
        assert!(decode_pem_blocks(pem).is_err());
    }

    #[test]
    fn private_key_supports_pkcs8_pkcs1_sec1() {
        for label in ["PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"] {
            let pem = format!("-----BEGIN {}-----\nAQID\n-----END {}-----\n", label, label);
            assert!(parse_private_key(&pem).is_ok());
        }
        assert!(parse_private_key(
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAQID\n-----END ENCRYPTED PRIVATE KEY-----\n"
        )
        .is_err());
    }
}
