use std::sync::{Arc, Mutex};

use rcgen::{CertificateParams, KeyPair};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring as ring_provider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, ServerConfig, SignatureScheme,
};

use crate::crypto::fingerprint;
use crate::error::{Error, Result};

pub const SERVER_NAME: &str = "shuttercast.local";

pub type FingerprintSlot = Arc<Mutex<Option<[u8; 32]>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub certificate_pem: String,
    pub key_pem: String,
}

impl Identity {
    pub fn generate(common_name: &str) -> Result<Self> {
        let key =
            KeyPair::generate().map_err(|err| Error::Tls(format!("key generation: {err}")))?;
        let params = CertificateParams::new(vec![common_name.to_string()])
            .map_err(|err| Error::Tls(format!("certificate parameters: {err}")))?;
        let certificate = params
            .self_signed(&key)
            .map_err(|err| Error::Tls(format!("self signed certificate: {err}")))?;
        Ok(Self {
            certificate_pem: certificate.pem(),
            key_pem: key.serialize_pem(),
        })
    }

    pub fn from_pem(certificate_pem: &str, key_pem: &str) -> Result<Self> {
        let identity = Self {
            certificate_pem: certificate_pem.to_string(),
            key_pem: key_pem.to_string(),
        };
        identity.parts()?;
        Ok(identity)
    }

    pub fn fingerprint(&self) -> Result<[u8; 32]> {
        let (certificate, _) = self.parts()?;
        Ok(fingerprint(certificate.as_ref()))
    }

    pub fn pairing_code_at(&self, rotation_secs: u64, unix_secs: u64) -> Result<String> {
        Ok(crate::crypto::rotating_code_at(
            self.key_pem.as_bytes(),
            rotation_secs,
            unix_secs,
        ))
    }

    pub fn current_pairing_code(&self, rotation_secs: u64) -> Result<String> {
        self.pairing_code_at(rotation_secs, crate::crypto::now_unix_secs())
    }

    fn parts(&self) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
        let certificate = pem::parse(&self.certificate_pem)
            .map_err(|err| Error::Tls(format!("certificate pem: {err}")))?;
        let key = pem::parse(&self.key_pem).map_err(|err| Error::Tls(format!("key pem: {err}")))?;
        Ok((
            CertificateDer::from(certificate.into_contents()),
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.into_contents())),
        ))
    }
}

#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(ring_provider::default_provider())
}

pub fn server_name() -> Result<ServerName<'static>> {
    ServerName::try_from(SERVER_NAME).map_err(|err| Error::Tls(err.to_string()))
}

pub fn server_config(identity: &Identity) -> Result<Arc<ServerConfig>> {
    let (certificate, key) = identity.parts()?;
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|err| Error::Tls(err.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .map_err(|err| Error::Tls(err.to_string()))?;
    Ok(Arc::new(config))
}

pub fn client_config() -> Result<(Arc<ClientConfig>, FingerprintSlot)> {
    let seen = FingerprintSlot::default();
    let verifier = FingerprintVerifier {
        seen: seen.clone(),
        provider: provider(),
    };
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|err| Error::Tls(err.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok((Arc::new(config), seen))
}

#[derive(Debug)]
struct FingerprintVerifier {
    seen: FingerprintSlot,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        *self.seen.lock().unwrap() = Some(fingerprint(end_entity.as_ref()));
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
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
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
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
    fn identities_round_trip_through_pem() {
        let identity = Identity::generate("Shuttercast Pixel").unwrap();
        let reloaded = Identity::from_pem(&identity.certificate_pem, &identity.key_pem).unwrap();
        assert_eq!(reloaded, identity);
        assert_eq!(
            reloaded.fingerprint().unwrap(),
            identity.fingerprint().unwrap()
        );
        assert!(server_config(&reloaded).is_ok());
    }

    #[test]
    fn broken_pem_is_rejected() {
        assert!(Identity::from_pem("not a certificate", "not a key").is_err());
        let identity = Identity::generate("x").unwrap();
        assert!(Identity::from_pem(&identity.certificate_pem, "garbage").is_err());
    }

    #[test]
    fn client_config_builds() {
        let (config, seen) = client_config().unwrap();
        assert!(seen.lock().unwrap().is_none());
        assert_eq!(config.alpn_protocols.len(), 0);
    }
}
