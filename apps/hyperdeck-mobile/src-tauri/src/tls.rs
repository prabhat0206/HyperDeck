use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use subtle::ConstantTimeEq;

#[derive(Debug)]
struct PinnedCertVerifier {
    expected_fp: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = sha256_hex(end_entity.as_ref());
        let expected = self.expected_fp.trim().to_ascii_lowercase();
        if actual.len() == 64
            && expected.len() == 64
            && actual.as_bytes().ct_eq(expected.as_bytes()).unwrap_u8() == 1
        {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(format!(
                "TLS fingerprint mismatch: got {}, expected {}",
                &actual[..actual.len().min(12)],
                &expected[..expected.len().min(12)]
            )))
        }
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

#[derive(Debug)]
pub struct ProbeCertInfo {
    pub fingerprint: String,
    pub common_name: Option<String>,
}

#[derive(Debug)]
struct ProbeVerifier {
    captured: Mutex<Option<ProbeCertInfo>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for ProbeVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let fp = sha256_hex(end_entity.as_ref());
        let cn = extract_hyperdeck_cn(end_entity.as_ref());
        *self.captured.lock().unwrap() = Some(ProbeCertInfo {
            fingerprint: fp,
            common_name: cn,
        });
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

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

pub fn fingerprint_check(fp: &str) -> String {
    let clean = fp.trim();
    if clean.len() < 8 {
        clean.to_ascii_uppercase()
    } else {
        format!(
            "{} {}",
            clean[..4].to_ascii_uppercase(),
            clean[4..8].to_ascii_uppercase()
        )
    }
}

pub fn pinned_tls_config(expected_fp: &str) -> ClientConfig {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedCertVerifier {
        expected_fp: expected_fp.to_string(),
        provider,
    });
    ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth()
}

pub async fn probe_tls_certificate(
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> Option<ProbeCertInfo> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(ProbeVerifier {
        captured: Mutex::new(None),
        provider,
    });
    let cfg = Arc::new(
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_no_client_auth(),
    );
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let addr = format!("{}:{}", host, port);
    let tcp = tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    .ok()?
    .ok()?;
    let server_name = ServerName::try_from(host.to_string()).ok()?;
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        connector.connect(server_name, tcp),
    )
    .await
    .ok()?
    .ok()?;
    verifier.captured.lock().unwrap().take()
}

fn extract_hyperdeck_cn(der: &[u8]) -> Option<String> {
    // Search UTF-8 / PrintableString occurrences of "HyperDeck agent (" or "DeskBox agent (" or "PhoneBox agent ("
    let hay = String::from_utf8_lossy(der);
    for prefix in ["HyperDeck agent (", "DeskBox agent (", "PhoneBox agent ("] {
        if let Some(idx) = hay.find(prefix) {
            let after = &hay[idx + prefix.len()..];
            if let Some(end) = after.find(')') {
                let name = after[..end].trim();
                if !name.is_empty() && name.len() <= 64 {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}
