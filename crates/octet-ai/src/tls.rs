//! The certificate authorities octet trusts, shared by every connection it opens.
//!
//! octet trusts the operating system's certificate store and a bundled list of
//! public roots. The OS store is what makes a private certificate authority
//! work, such as the one behind a TLS-inspecting proxy or a self-hosted
//! gateway. The bundled list keeps public hosts reachable where no store can be
//! read.
//!
//! Reading the OS store is slow on some systems (about 90 ms from the macOS
//! keychain), and reqwest and tokio-tungstenite would read it again for every
//! client and every connection. Here it is read once per process, and not when
//! a client is built: startup builds clients before the first frame is drawn.
//! [`prewarm`] reads it on a background thread, and otherwise the first TLS
//! handshake does.

use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

/// TLS settings for an HTTP client: pass them to reqwest's
/// `use_preconfigured_tls`. A client built without them trusts only the bundled
/// public roots, and fails behind TLS inspection or a private CA.
pub fn client_config() -> rustls::ClientConfig {
    let mut config = shared().as_ref().clone();
    // reqwest offers HTTP/2 only on a TLS setup it built itself.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config
}

/// TLS settings for a WebSocket connection, which is an HTTP/1.1 upgrade and
/// so offers no ALPN.
pub(crate) fn websocket_config() -> Arc<rustls::ClientConfig> {
    Arc::clone(shared())
}

/// Read the OS store on a background thread, so the first connection of the
/// process doesn't wait for it.
pub fn prewarm() {
    // Without the thread the first handshake simply reads the store itself.
    let _ = std::thread::Builder::new()
        .name("octet-tls-trust".to_owned())
        .spawn(|| {
            trust().roots();
        });
}

fn shared() -> &'static Arc<rustls::ClientConfig> {
    static SHARED: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    SHARED.get_or_init(|| {
        Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::clone(&trust().provider))
                .with_safe_default_protocol_versions()
                .expect("ring supports rustls's default TLS versions")
                // Not a relaxation: `Trust` hands every check to rustls's own
                // WebPKI verifier. This is only how rustls takes a verifier
                // whose roots are not known yet.
                .dangerous()
                .with_custom_certificate_verifier(Arc::clone(trust()) as Arc<dyn ServerCertVerifier>)
                .with_no_client_auth(),
        )
    })
}

fn trust() -> &'static Arc<Trust> {
    static TRUST: OnceLock<Arc<Trust>> = OnceLock::new();
    TRUST.get_or_init(|| {
        Arc::new(Trust {
            provider: Arc::new(rustls::crypto::ring::default_provider()),
            roots: OnceLock::new(),
        })
    })
}

/// rustls's WebPKI verifier over the OS store and the bundled roots, built the
/// first time it is asked to check anything.
#[derive(Debug)]
struct Trust {
    provider: Arc<CryptoProvider>,
    roots: OnceLock<Arc<WebPkiServerVerifier>>,
}

impl Trust {
    fn roots(&self) -> &WebPkiServerVerifier {
        self.roots.get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            // `SSL_CERT_FILE` replaces the OS store here. Entries that can't be
            // read or parsed are skipped: old stores hold a few, and the
            // bundled roots already cover public hosts.
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&self.provider))
                .build()
                .expect("the bundled roots are never empty")
        })
    }
}

impl ServerCertVerifier for Trust {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.roots()
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.roots().verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.roots().verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.roots().supported_verify_schemes()
    }
}

/// Whether the OS store has been read yet in this process.
#[cfg(test)]
pub(crate) fn store_was_read() -> bool {
    trust().roots.get().is_some()
}
