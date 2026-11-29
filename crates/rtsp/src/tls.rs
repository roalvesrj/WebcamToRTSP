//! TLS material for RTSPS.

use std::net::IpAddr;
use std::sync::Arc;

use rcgen::{CertificateParams, DnType, KeyPair, SanType, date_time_ymd};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::TlsAcceptor;

use crate::error::RtspError;

/// PEM-encoded certificate and private key.
#[derive(Debug, Clone)]
pub struct TlsMaterial {
    /// Certificate chain in PEM form.
    pub cert_pem: String,
    /// PKCS#8 private key in PEM form.
    pub key_pem: String,
}

impl TlsMaterial {
    /// Generates a self-signed certificate valid until 2036.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::Tls`] when certificate generation fails.
    pub fn self_signed(hosts: &[String], ips: &[IpAddr]) -> Result<Self, RtspError> {
        let mut params = CertificateParams::new(hosts.to_vec())
            .map_err(|error| RtspError::Tls(error.to_string()))?;
        params
            .distinguished_name
            .push(DnType::CommonName, "webcam2rtsp");
        params
            .subject_alt_names
            .extend(ips.iter().copied().map(SanType::IpAddress));
        params.not_before = date_time_ymd(2024, 1, 1);
        params.not_after = date_time_ymd(2036, 1, 1);

        let key_pair = KeyPair::generate().map_err(|error| RtspError::Tls(error.to_string()))?;
        let certificate = params
            .self_signed(&key_pair)
            .map_err(|error| RtspError::Tls(error.to_string()))?;

        Ok(Self {
            cert_pem: certificate.pem(),
            key_pem: key_pair.serialize_pem(),
        })
    }

    /// Builds a rustls acceptor from the stored PEM documents.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::Tls`] when the PEM or TLS configuration is invalid.
    pub fn acceptor(&self) -> Result<TlsAcceptor, RtspError> {
        let mut cert_reader = self.cert_pem.as_bytes();
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| RtspError::Tls(format!("parse certificate: {error}")))?;
        if certs.is_empty() {
            return Err(RtspError::Tls("certificate PEM is empty".to_owned()));
        }

        let mut key_reader = self.key_pem.as_bytes();
        let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_reader)
            .map_err(|error| RtspError::Tls(format!("parse private key: {error}")))?
            .ok_or_else(|| RtspError::Tls("private key PEM is empty".to_owned()))?;

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| RtspError::Tls(error.to_string()))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|error| RtspError::Tls(error.to_string()))?;

        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_usable_acceptor() {
        let material = TlsMaterial::self_signed(
            &["localhost".to_owned()],
            &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)],
        )
        .expect("certificate");
        assert!(material.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(material.key_pem.contains("PRIVATE KEY"));
        material.acceptor().expect("acceptor");
    }
}
