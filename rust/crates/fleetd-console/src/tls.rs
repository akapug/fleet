//! The console's HTTP surface (`crate::http::Console::serve_peer`) already speaks over a generic
//! `Read + Write` stream. This module wraps an accepted `TcpStream` in a rustls `ServerConnection`
//! BEFORE dispatch, so every byte that reaches `serve_peer` is TLS plaintext and every byte it writes
//! goes back over the wire encrypted. The seam is deliberate: no reverse proxy, no forwarded headers,
//! and the peer identity `serve_peer` sees is the TCP peer the accept loop read, unchanged.
//!
//! OPT-IN and FAIL CLOSED. When `console.tls` is off (the default) nothing here runs: no certificate
//! is read, no `ServerConnection` is built, and the listener serves plaintext exactly as before. When
//! `console.tls` is on, a peer that does not complete the TLS handshake never reaches `serve_peer`;
//! its connection ends. There is no downgrade path from a TLS listener to plaintext.
//!
//! Tailnet-IP only: `console.tls` is refused unless `console.tailnet_bind` and `console.tailnet_peers`
//! are set (`crate::listen::validate_tailnet_door`), and the TLS listener is only started on the
//! tailnet door. A loopback or LAN listener never turns this on.
//!
//! The crypto provider is rustls' own: this crate depends on rustls with the `ring` feature and
//! `default-features = false`, so `ServerConfig::builder()` resolves the provider rustls ships for
//! that configuration. The reserved token never appears in this crate's source (fleetd-infra owns it
//! by the infra-only gate), and the provider is named through the feature, never through code.

use std::io::{self, Read, Write};
use std::sync::Arc;

use fleetd_infra::fs::read_regular;
use rustls::server::ServerConfig;
use rustls::{ServerConnection, StreamOwned};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

/// The TLS key material a `console.tls` listener serves: a PEM certificate chain and a PEM private key.
#[derive(Clone, Debug)]
pub struct TlsMaterial {
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
}

impl TlsMaterial {
    /// Read the certificate chain and private key from the given PEM files, parse them once, and fail
    /// at start on any problem (fail closed: a bad key or chain never reaches the accept loop).
    pub fn read(cert_path: &str, key_path: &str) -> io::Result<Self> {
        let cert_pem = read_regular(std::path::Path::new(cert_path))
            .map_err(|e| io::Error::new(e.kind(), format!("tls cert {cert_path}: {e}")))?;
        let key_pem = read_regular(std::path::Path::new(key_path))
            .map_err(|e| io::Error::new(e.kind(), format!("tls key {key_path}: {e}")))?;
        let material = Self { cert_pem, key_pem };
        // Parse once here so a malformed key or chain refuses at start, not on the first handshake.
        material.server_config()?;
        Ok(material)
    }

    /// The rustls server configuration this material serves: normal certificate validation, the
    /// default protocol versions and cipher suites rustls ships. No custom provider, no FIPS, no
    /// downgrade. A bad key or chain is an error here, never a silent plaintext.
    pub fn server_config(&self) -> io::Result<Arc<ServerConfig>> {
        let certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(&self.cert_pem)
                .map(|r| r.map_err(|e| io::Error::other(format!("tls cert PEM: {e}"))))
                .collect::<Result<_, _>>()?;
        if certs.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "tls cert holds no PEM section"));
        }
        let key = PrivateKeyDer::from_pem_slice(&self.key_pem)
            .map_err(|e| io::Error::other(format!("tls private key: {e}")))?;
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| io::Error::other(format!("tls server config: {e}")))
            .map(Arc::new)
    }
}

/// Wrap one accepted stream in a TLS server connection and drive the handshake to completion. The
/// returned [`TlsStream`] is a `Read + Write` over the DECRYPTED plaintext: reading yields the client's
/// bytes, writing sends the server's bytes encrypted. A handshake failure is returned as an `io::Error`
/// and the caller drops the connection (fail closed: no plaintext is ever served on a TLS listener).
///
/// The stream is moved in: the wrapper owns both the rustls connection and the socket, so it is
/// `Send` and lives as long as the frame that holds it.
pub fn wrap_server(stream: std::net::TcpStream, config: Arc<ServerConfig>) -> io::Result<TlsStream> {
    let conn = ServerConnection::new(Arc::clone(&config))
        .map_err(|e| io::Error::other(format!("tls connection init: {e}")))?;
    // StreamOwned's Read/Write impls drive the handshake on first use: `prepare_read` calls
    // `complete_prior_io`, which completes the handshake if still handshaking. No manual IO here —
    // the first read or write from `serve_peer` completes the handshake before any application byte.
    let owned = StreamOwned::new(conn, stream);
    Ok(TlsStream { inner: owned })
}

/// A TLS-wrapped stream: `Read` and `Write` over the plaintext the peer sent and the plaintext this
/// side sends. It owns the rustls connection and the underlying socket, so it is `Send` and lives as
/// long as the frame that holds it.
pub struct TlsStream {
    inner: StreamOwned<ServerConnection, std::net::TcpStream>,
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl TlsStream {
    /// How long one read waits for the peer's bytes.
    pub(crate) fn set_read_timeout(&self, limit: std::time::Duration) -> io::Result<()> {
        self.inner.sock.set_read_timeout(Some(limit))
    }

    /// Send the TLS close_notify alert and flush it, so the peer sees a clean TLS shutdown rather
    /// than a bare TCP close. rustls does NOT send close_notify on drop: without this the peer's
    /// next read ends in `UnexpectedEof` instead of a clean end of stream. A failure here is not
    /// fatal — the response is already on the wire; the connection ends either way.
    pub fn send_close_notify(&mut self) {
        self.inner.conn.send_close_notify();
        let _ = self.inner.flush();
    }
}
