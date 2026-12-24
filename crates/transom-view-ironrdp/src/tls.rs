// SPDX-License-Identifier: Apache-2.0
//! TLS for the RDP connection, with Transom's certificate flow (PLAN §9).
//!
//! The handshake checks the server's certificate against the system CAs but completes
//! either way, recording the result. The engine then decides, before CredSSP sends
//! anything: a certificate the CAs vouch for connects, any other goes to the UI as a
//! [`CertificatePrompt`](transom_view_core::engine::CertPrompt), where Transom's
//! trust-on-first-use store answers or the user does. The handshake's signature checks
//! (that the server holds the certificate's key) are rustls's and always apply.
//!
//! This doesn't use `ironrdp-tls`: its rustls configuration logs session keys to
//! `$SSLKEYLOGFILE`, and its certificate callback blocks the handshake on the decision.

use std::io;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, DigitallySignedStruct, RootCertStore, SignatureScheme};
use x509_cert::der::Decode as _;

pub type TlsStream<S> = tokio_rustls::client::TlsStream<S>;

/// The server certificate, as the handshake found it.
#[derive(Debug)]
pub struct ServerCert {
    pub der: Vec<u8>,
    /// Why the system CAs don't vouch for it; `None` if they do.
    pub ca_error: Option<String>,
    pub subject: String,
    pub issuer: String,
    /// The subject public key, which CredSSP binds the authentication to.
    pub public_key: Vec<u8>,
}

/// Upgrade `stream` to TLS 1.2 or later. `host` is the name the user connected to
/// (or the redirection target), checked against the certificate.
pub async fn upgrade<S>(stream: S, host: &str) -> io::Result<(TlsStream<S>, ServerCert)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // ring rather than aws-lc-rs (rustls's default): both are C and assembly
    // underneath, but aws-lc needs cmake to build.
    // rustls 0.23.48 deprecates ring's provider because it lacks post-quantum key
    // exchange (ML-KEM); RDP servers don't offer that today. Revisit (#20).
    #[expect(deprecated, reason = "ring has no ML-KEM; see above")]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(RecordingVerifier::new(provider.clone()));
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions() // TLS 1.2 and 1.3
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();

    let name = ServerName::try_from(host.trim_start_matches('[').trim_end_matches(']'))
        .map_err(io::Error::other)?
        .to_owned();
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await?;
    tls.flush().await?;

    let der = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or_else(|| io::Error::other("the server sent no certificate"))?
        .to_vec();
    let cert = x509_cert::Certificate::from_der(&der).map_err(io::Error::other)?;
    let tbs = cert.tbs_certificate();
    let public_key = tbs
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| io::Error::other("the certificate's public key isn't byte-aligned"))?
        .to_vec();
    let ca_error = verifier
        .result
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_else(|| Err("the handshake didn't check the certificate".into()))
        .err();
    Ok((
        tls,
        ServerCert {
            der,
            ca_error,
            subject: tbs.subject().to_string(),
            issuer: tbs.issuer().to_string(),
            public_key,
        },
    ))
}

/// Checks the chain and name against the system CAs, records the outcome, and lets
/// the handshake continue; the engine acts on the outcome afterwards.
#[derive(Debug)]
struct RecordingVerifier {
    /// `None` if the system has no usable CA certificates.
    webpki: Option<Arc<WebPkiServerVerifier>>,
    algorithms: WebPkiSupportedAlgorithms,
    result: Mutex<Option<Result<(), String>>>,
}

impl RecordingVerifier {
    fn new(provider: Arc<CryptoProvider>) -> Self {
        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(native.certs);
        let algorithms = provider.signature_verification_algorithms;
        let webpki = (!roots.is_empty())
            .then(|| WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build())
            .and_then(Result::ok);
        Self {
            webpki,
            algorithms,
            result: Mutex::new(None),
        }
    }
}

impl ServerCertVerifier for RecordingVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let outcome = match &self.webpki {
            Some(v) => v
                .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            None => Err("this system has no CA certificates".into()),
        };
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
        // Not a decision: the engine makes it before anything is sent (see the module).
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
