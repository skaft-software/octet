//! A loopback TLS server whose certificate is signed by a private CA.
//!
//! No trust store contains that CA, so a client trusts this server only when
//! `SSL_CERT_FILE` names [`CA_PEM`]. That is where a private gateway or a
//! TLS-inspecting proxy puts every client. Shared by this crate's unit tests
//! and the setup acceptance test in `octet-coding-agent`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// The private CA's certificate, in the PEM form `SSL_CERT_FILE` takes.
pub const CA_PEM: &str = include_str!("../fixtures/private-ca/ca.pem");

/// One accepted connection. The handshake runs on its first read or write.
pub type TlsStream = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// Hand every connection to `handle`, one at a time, until the test process exits.
pub fn serve(handle: impl Fn(TlsStream) + Send + 'static) -> SocketAddr {
    let certificate =
        CertificateDer::from_pem_slice(include_bytes!("../fixtures/private-ca/server.pem"))
            .expect("fixture certificate");
    let key =
        PrivateKeyDer::from_pem_slice(include_bytes!("../fixtures/private-ca/server-key.pem"))
            .expect("fixture key");
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("protocol versions")
    .with_no_client_auth()
    .with_single_cert(vec![certificate], key)
    .expect("fixture identity");
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let address = listener.local_addr().expect("listener address");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // A client that refuses the certificate goes quiet; don't wait on it forever.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let connection =
                rustls::ServerConnection::new(Arc::clone(&config)).expect("server connection");
            handle(rustls::StreamOwned::new(connection, stream));
        }
    });
    address
}

/// Answer one HTTP request with `body` as JSON. A client that refused the
/// certificate never sends a request, and gets no answer.
pub fn answer_json(mut stream: TlsStream, body: &str) {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(count) if count > 0 && request.len() < 64 * 1024 => {
                request.extend_from_slice(&chunk[..count]);
            }
            _ => return,
        }
    }
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.conn.send_close_notify();
    let _ = stream.flush();
}
